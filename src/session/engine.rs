use super::control::Control;
use super::input::{self, Input};
use super::media::{Media, Sockets};
use super::negotiation::Negotiation;
use super::sources::Sources;
use super::{Command, Config, Event, Events, Stage};
use crate::error::{Error, Result};
use crate::media::VideoCodec;
use crate::message::clipboard::{self, Content};
use crate::message::{CursorImage, Cursors, InputSource, Layout, Messages, Rect, ServerMessage, client};
use crate::offer::Offer;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const TICK: Duration = Duration::from_millis(500);
// The receiver feedback interval, as in Apple's client
const FEEDBACK: Duration = Duration::from_millis(50);

// If no decoder config arrives this long after the answer, the session gives up, about as long as Apple's client waits.
// On a lossy path the first keyframe often arrives incomplete, and the keyframes asked for meanwhile are more chances.
const MEDIA_START: Duration = Duration::from_secs(10);

/// Session state once the record layer is on. One task handles the control channel, UDP, timers, and commands.
///
/// - Record sequence numbers and CBC state are tied to send order, so only this task sends on the control channel.
pub struct Engine<'a> {
    control: Control,
    sockets: Sockets,
    media: Media,
    input: Input,
    negotiation: Negotiation,
    messages: Messages,
    cursors: Cursors,
    // The latest cursor shape, and whether the Mac hid it until the pointer moves
    cursor: Option<Arc<CursorImage>>,
    cursor_hidden: bool,
    // The latest resize asked before the first frame, sent once it arrives, since its framebuffer request derails the
    // start
    held_resize: Option<Vec<u8>>,
    // The token of the latest request for the Mac's clipboard kinds. An offer with another token is stale.
    clipboard_token: u32,
    // The Mac's input source and keys, kept across attempts
    sources: &'a mut Sources,
}

// Whichever awaited source finished first
enum Wake {
    Tcp(Result<Vec<Vec<u8>>>),
    Video(std::io::Result<(usize, SocketAddr)>),
    Audio(std::io::Result<(usize, SocketAddr)>),
    Tick,
    Feedback,
    Retry,
    Deadline,
    Switched,
    Command(Option<Command>),
}

impl<'a> Engine<'a> {
    /// `codec` is the codec to request in this attempt. If HEVC does not start, the session retries with H.264.
    pub fn new(
        control: Control,
        sockets: Sockets,
        config: &Config,
        codec: VideoCodec,
        sources: &'a mut Sources,
    ) -> Self {
        let offer = Offer::new(config.audio, codec);
        sources.connect();

        Self {
            media: Media::new(sockets.clone(), &offer, codec),
            input: Input::new(control.keys().clone(), config.double_click),
            control,
            sockets,
            negotiation: Negotiation::new(offer),
            messages: Messages::default(),
            cursors: Cursors::default(),
            cursor: None,
            cursor_hidden: false,
            held_resize: None,
            clipboard_token: 0,
            sources,
        }
    }

    pub async fn run(mut self, commands: &mut mpsc::UnboundedReceiver<Command>, events: &mut Events) -> Result<()> {
        events.send(Event::Progress(Stage::Offer)).await?;

        let mut outgoing = Vec::new();
        self.start(&mut outgoing).await?;
        events.publish(&mut outgoing).await?;

        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut feedback = tokio::time::interval(FEEDBACK);
        feedback.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut tcp_buffer = vec![0; 64 << 10];
        let mut video_buffer = vec![0; 2048];
        let mut audio_buffer = vec![0; 2048];
        let (video, audio) = (self.sockets.video.clone(), self.sockets.audio.clone());

        loop {
            let deadline = self.media.deadline();
            let retry = self.negotiation.deadline();
            let switched = self.sources.deadline();

            let wake = tokio::select! {
                opened = self.control.receive(&mut tcp_buffer) => Wake::Tcp(opened),
                received = video.recv_from(&mut video_buffer) => Wake::Video(received),
                received = audio.recv_from(&mut audio_buffer) => Wake::Audio(received),
                _ = ticker.tick() => Wake::Tick,
                _ = feedback.tick() => Wake::Feedback,
                _ = sleep_until(retry) => Wake::Retry,
                _ = sleep_until(deadline) => Wake::Deadline,
                _ = sleep_until(switched) => Wake::Switched,
                command = commands.recv() => Wake::Command(command),
            };

            let now = Instant::now();

            match wake {
                Wake::Tcp(opened) => self.receive(opened?, now, &mut outgoing).await?,
                Wake::Video(received) => {
                    if let Some((len, from)) = datagram(received)? {
                        self.media.receive(&video_buffer[..len], from, now, &mut outgoing).await;
                    }
                }
                Wake::Audio(received) => {
                    if let Some((len, from)) = datagram(received)? {
                        self.media.receive_audio(&audio_buffer[..len], from, now, &mut outgoing);
                    }
                }
                Wake::Tick => self.tick(now, &mut outgoing).await?,
                Wake::Feedback => self.media.feedback(now).await,
                Wake::Retry => self.retry(now).await?,
                Wake::Deadline => self.media.drain(now, &mut outgoing).await,
                Wake::Switched => {
                    let messages = self.sources.switched();
                    self.send_all(messages).await?;
                }
                Wake::Command(None) => return Ok(()),
                Wake::Command(Some(command)) => self.command(command, now, &mut outgoing).await?,
            }

            events.publish(&mut outgoing).await?;
        }
    }

    // Requests sent right after the record layer turns on. A non-incremental full-area request wakes the TCP side, and
    // the server asks for the media offer once its display is ready.
    async fn start(&mut self, outgoing: &mut Vec<Event>) -> Result<()> {
        // The encoding list is sent again over the record layer even though the plaintext prelude had it, matching
        // Apple's client order.
        self.control.send(&client::set_encodings()).await?;
        self.control.send(&client::AUTO_CLIPBOARD).await?;
        self.control
            .send(&client::framebuffer_request(false, u16::MAX, u16::MAX))
            .await?;

        let (early, opened) = self.control.backlog()?;
        self.rects(early, Instant::now(), outgoing).await?;
        self.receive(opened, Instant::now(), outgoing).await
    }

    async fn receive(&mut self, bodies: Vec<Vec<u8>>, now: Instant, outgoing: &mut Vec<Event>) -> Result<()> {
        for body in bodies {
            self.messages.push(&body);
            self.dispatch(now, outgoing).await?;
        }

        Ok(())
    }

    async fn dispatch(&mut self, now: Instant, outgoing: &mut Vec<Event>) -> Result<()> {
        while let Some(message) = self.messages.pop()? {
            match message {
                ServerMessage::FramebufferUpdate(rects) => self.rects(rects, now, outgoing).await?,
                ServerMessage::ClipboardChanged => {
                    self.clipboard_token = self.clipboard_token.wrapping_add(1).max(1);
                    self.control
                        .send(&client::clipboard_offer_request(self.clipboard_token))
                        .await?;
                }
                ServerMessage::ClipboardRequested => outgoing.push(Event::ClipboardRequested),
                ServerMessage::CursorHidden => {
                    self.cursor_hidden = true;
                    outgoing.push(Event::CursorHidden);
                }
                // A malformed clipboard body does not misalign message boundaries, so only that content is dropped and
                // the session stays up.
                ServerMessage::Clipboard(message) => match clipboard::parse(&message) {
                    Ok(Content::Offer { token, kinds }) if token == self.clipboard_token => {
                        outgoing.push(Event::ClipboardOffer(kinds));
                    }
                    Ok(Content::Data(items)) => outgoing.push(Event::Clipboard(items)),
                    Ok(Content::Offer { .. }) | Err(_) => {}
                },
                ServerMessage::Status(_) | ServerMessage::Ignored(_) => {}
            }
        }

        Ok(())
    }

    // A malformed rectangle body (cursor image, layout) drops only that rectangle; message boundaries were already
    // checked.
    async fn rects(&mut self, rects: Vec<Rect>, now: Instant, outgoing: &mut Vec<Event>) -> Result<()> {
        for rect in rects {
            match rect {
                Rect::KeyExchange(_) => return Err(Error::Rekey),
                Rect::Cursor {
                    hotspot,
                    size,
                    cache_id,
                    data,
                } => {
                    if let Ok(Some(image)) = self.cursors.apply(hotspot, size, cache_id, &data) {
                        self.cursor = Some(image.clone());
                        self.cursor_hidden = false;
                        outgoing.push(Event::Cursor(image));
                    }

                    // Requesting right after a cursor rectangle keeps the next shape updates coming.
                    self.control.send(&client::framebuffer_request(true, 1, 1)).await?;
                }
                Rect::Layout(body) => {
                    let Ok(layout) = Layout::parse(&body) else {
                        continue;
                    };

                    self.input.resize(layout.pixels);
                    outgoing.push(Event::Layout(layout));

                    // Request even for a same-size layout (login, lock, session switch), or the cursor shape freezes.
                    self.control
                        .send(&client::framebuffer_request(false, u16::MAX, u16::MAX))
                        .await?;
                }
                // The server asks for the offer whenever it opens a stream, and the first answer with a size moves on
                // to the media stage.
                Rect::MediaStream(body) | Rect::Unknown { rest: body, .. } if Offer::requested(&body) => {
                    self.control.send(&self.negotiation.request(now)).await?;
                }
                Rect::MediaStream(body) | Rect::Unknown { rest: body, .. } => {
                    if self.negotiation.answer(&body, now) {
                        outgoing.push(Event::Progress(Stage::Media));
                    }
                }
                Rect::InputSource(body) => {
                    let Some(source) = InputSource::parse(&body) else {
                        continue;
                    };

                    let messages = self.sources.reported(source.clone(), now);
                    self.send_all(messages).await?;
                    outgoing.push(Event::InputSource(source));
                }
                Rect::Skipped(_) => {}
            }
        }

        Ok(())
    }

    async fn tick(&mut self, now: Instant, outgoing: &mut Vec<Event>) -> Result<()> {
        self.media.tick().await;

        let Some(answered) = self.negotiation.answered() else {
            return Ok(());
        };

        outgoing.push(Event::Stats(self.media.stats(self.negotiation.offers())));

        if !self.media.started() {
            if now.duration_since(answered) > MEDIA_START {
                return Err(self.abort());
            }

            return Ok(());
        }

        // No framebuffer requests until the first keyframe, since an update without parameter sets derails the start.
        if self.media.framed() {
            self.control.send(&client::framebuffer_request(true, 1, 1)).await?;

            if let Some(display) = self.held_resize.take() {
                self.resize(&display).await?;
            }
        }

        self.media.watch(now, answered, outgoing).await;
        Ok(())
    }

    async fn command(&mut self, command: Command, now: Instant, outgoing: &mut Vec<Event>) -> Result<()> {
        match command {
            Command::Key { keysym, usage, down } => {
                let message = match self.sources.keycode(keysym, usage) {
                    Some(keycode) => self.input.key(keysym, keycode, down, now),
                    None => client::key(keysym, down).to_vec(),
                };

                match self.sources.hold(message) {
                    Some(message) => self.control.send(&message).await,
                    None => Ok(()),
                }
            }
            // Unlike a typed key, it does not wait for an input source switch, since it types nothing.
            Command::Dock(feature) => {
                let message = self.input.key(feature.keysym(), feature.keycode(), true, now);
                self.control.send(&message).await
            }
            Command::Language(language) => {
                let messages = self.sources.language(language, now);
                self.send_all(messages).await
            }
            Command::SyncKeyboardLanguage(on) => {
                let messages = self.sources.sync(on, now);
                self.send_all(messages).await
            }
            Command::Input(event, at) => {
                let pointer = matches!(event, input::Event::Pointer { .. });
                let Some(message) = self.input.handle(event, at) else {
                    return Ok(());
                };

                // The Mac shows a hidden cursor once the pointer moves, but sends no shape when it has not changed.
                if pointer && self.cursor_hidden {
                    self.cursor_hidden = false;
                    outgoing.extend(self.cursor.clone().map(Event::Cursor));
                }

                self.control.send(&message).await
            }
            Command::Clipboard(message) => self.control.send(&message).await,
            // A server gone quiet on a still screen ignores keyframe requests. Resend the offer instead; the server
            // opens a new stream and sends a config and keyframe even for a still screen.
            Command::Keyframe if !self.media.active(now) => match self.negotiation.reoffer(now) {
                Some(offer) => self.control.send(&offer).await,
                None => Ok(()),
            },
            Command::Keyframe => {
                self.media.request_keyframe(now).await;
                Ok(())
            }
            Command::Resize(display) if !self.media.framed() => {
                self.held_resize = Some(display);
                Ok(())
            }
            Command::Resize(display) => {
                // A newer size replaces one still held for the first frame.
                self.held_resize = None;
                self.resize(&display).await
            }
        }
    }

    async fn send_all(&mut self, messages: Vec<Vec<u8>>) -> Result<()> {
        for message in messages {
            self.control.send(&message).await?;
        }

        Ok(())
    }

    async fn resize(&mut self, display: &[u8]) -> Result<()> {
        self.control.send(display).await?;
        self.control
            .send(&client::framebuffer_request(false, u16::MAX, u16::MAX))
            .await
    }

    // Gives up the start when the server never answered, or sends the deferred resend after negotiation.
    async fn retry(&mut self, now: Instant) -> Result<()> {
        match self.negotiation.expire(now) {
            Some(offer) => self.control.send(&offer).await,
            None => Err(self.abort()),
        }
    }

    // When media does not start, reset the connection immediately (RST). Reconnecting only works once no session
    // lingers on the server.
    fn abort(&self) -> Error {
        self.control.abort();
        Error::NoMedia(Box::new(self.media.stats(self.negotiation.offers())))
    }
}

// Windows fails a UDP socket's next receive when the network answered one of its sends with an ICMP error, such as a
// port or host it could not reach for a moment (WSAECONNRESET) or a packet that expired on the way (WSAENETRESET). The
// socket keeps working and the path may recover, so these end nothing.
fn datagram(received: std::io::Result<(usize, SocketAddr)>) -> std::io::Result<Option<(usize, SocketAddr)>> {
    const WSAENETRESET: i32 = 10052;

    match received {
        Ok(received) => Ok(Some(received)),
        Err(error)
            if error.kind() == std::io::ErrorKind::ConnectionReset
                || (cfg!(windows) && error.raw_os_error() == Some(WSAENETRESET)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::datagram;
    use std::io::{Error, ErrorKind};
    use std::net::SocketAddr;

    #[test]
    fn an_icmp_error_on_receive_skips_the_datagram_and_others_end_the_session() {
        let from = SocketAddr::from(([192, 168, 0, 2], 5901));
        assert_eq!(datagram(Ok((12, from))).unwrap(), Some((12, from)));
        assert_eq!(datagram(Err(ErrorKind::ConnectionReset.into())).unwrap(), None);
        assert!(datagram(Err(Error::from(ErrorKind::PermissionDenied))).is_err());
    }
}
