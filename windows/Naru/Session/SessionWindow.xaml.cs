using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media.Animation;
using Microsoft.UI.Xaml.Media.Imaging;
using Naru.Core;
using Windows.Foundation;
using Windows.Graphics;

namespace Naru.Session;

/// <summary>
/// The window of one live session, opened once authentication succeeds.
/// </summary>
/// <remarks>
/// <list type="bullet">
/// <item>Closing the window disconnects, as in Screen Sharing.</item>
/// <item>The virtual display follows the screen area's size. The picture is centered with black bars when the sizes differ.</item>
/// <item>Pointer positions are converted to the pixels of the Mac's latest layout. Touch goes to the trackpad emulation.</item>
/// <item>Any press, wheel, or touchpad contact first ends the momentum of the last scroll.</item>
/// <item>While the Mac's display changes size, the last picture stays blurred and stretched over the screen, as in Screen Sharing. The blur comes at once and fades once the new stream draws, or goes at once when no new stream is coming.</item>
/// </list>
/// </remarks>
internal sealed partial class SessionWindow : Window
{
    /// <summary>Height of the bar above the Mac's screen, in device-independent pixels</summary>
    public const double BarHeight = 48;

    // Windows has no system line height. Edge and Chrome scroll 100 DIPs a notch at the default 3 lines.
    private const float LineHeight = 100f / 3;

    private readonly Sessions sessions;
    private readonly Running session;
    private readonly Chrome chrome;
    private readonly Keyboard keyboard;
    private readonly Clipboard clipboard;
    private readonly MacCursor cursor;
    private readonly TouchCursor touchCursor;
    private readonly Momentum momentum;
    private readonly TouchScreen touchScreen;
    // Held so the tracker lives as long as the window
    private readonly Touchpad? touchpad;
    private readonly DispatcherQueueTimer resizing;
    private readonly Storyboard thaw = new();

    // The screen area size in DIPs the window opened for, until the first layout checks it
    private (double Width, double Height)? opening;
    private bool active;
    private bool menu;
    private bool closed;
    private bool settling;
    // The pixel size of the Mac's latest layout, which tells a new stream from the same one
    private (uint Width, uint Height)? pixels;

    public SessionWindow(Sessions sessions, Running session)
    {
        this.sessions = sessions;
        this.session = session;
        InitializeComponent();
        Bar.Height = BarHeight;

        chrome = new Chrome(this, Bar, [Toolbar, Actions], CaptionInset, Screen);
        AppIcon.Apply(Icon);
        AppWindow.SetIcon("Assets/Naru.ico");
        Rename(session.Host.Title);
        Size(session.Display);

        var handle = WinRT.Interop.WindowNative.GetWindowHandle(this);
        keyboard = new Keyboard(handle, session.Connection, App.Current.Preferences, () => DispatcherQueue.TryEnqueue(ToggleFullScreen));
        keyboard.FullScreen = FullScreen;
        clipboard = new Clipboard(session.Connection, App.Current.Preferences);
        cursor = new MacCursor(Screen);
        touchCursor = new TouchCursor(TouchImage);
        momentum = new Momentum(session.Connection);
        touchScreen = new TouchScreen(session.Connection, momentum, touchCursor);

        // Without the tracker, the touchpad still scrolls through the wheel handler, only in steps.
        try
        {
            touchpad = new Touchpad(Screen, session.Connection.Scroll, momentum, () => (float)(Place()?.PointsPerDip ?? 1));
        }
        catch (Exception error) when (error is COMException or InvalidOperationException)
        {
            Log.Error("Cannot take touchpad scrolling", error);
        }

        if (session.Cursor is { } shape)
        {
            cursor.Show(shape);
            touchCursor.Show(shape);
        }

        var fade = new DoubleAnimation { To = 0, Duration = TimeSpan.FromMilliseconds(300) };
        Storyboard.SetTarget(fade, Frozen);
        Storyboard.SetTargetProperty(fade, "Opacity");
        thaw.Children.Add(fade);

        resizing = DispatcherQueue.CreateTimer();
        resizing.Interval = TimeSpan.FromMilliseconds(500);
        resizing.IsRepeating = false;
        resizing.Tick += (_, _) => ResizeDisplay();

        AppWindow.Closing += (_, _) =>
        {
            momentum.Stop();
            chrome.Close();
            sessions.Close(session.Host.Id);
        };
        AppWindow.Changed += OnChanged;
        Activated += OnActivated;
        Closed += (_, _) =>
        {
            closed = true;
            keyboard.Dispose();
            clipboard.Dispose();
            cursor.Dispose();
        };

        session.Connection.Video.FirstFrame += () => DispatcherQueue.TryEnqueue(() =>
        {
            Loading.Visibility = Visibility.Collapsed;
            Settle();
        });
        Surface.Loaded += (_, _) => session.Connection.Video.Attach(Surface, PixelWidth, PixelHeight, Scale);
        Surface.SizeChanged += (_, _) => OnSurfaceChanged();
        Surface.CompositionScaleChanged += (_, _) => OnSurfaceChanged();

        Screen.PointerMoved += (_, e) => OnPointer(e, TouchPhase.Moved);
        Screen.PointerPressed += (_, e) => OnPointer(e, TouchPhase.Began);
        Screen.PointerReleased += (_, e) => OnPointer(e, TouchPhase.Ended);
        Screen.PointerCanceled += OnPointerEnded;
        Screen.PointerCaptureLost += OnPointerEnded;
        Screen.PointerWheelChanged += OnWheel;
        Screen.PointerExited += (_, _) => chrome.Leave();
    }

    private bool FullScreen => AppWindow.Presenter.Kind == AppWindowPresenterKind.FullScreen;

    // The screen area in physical pixels and the monitor scale it is drawn at
    private uint PixelWidth => (uint)Math.Round(Surface.ActualWidth * Surface.CompositionScaleX);
    private uint PixelHeight => (uint)Math.Round(Surface.ActualHeight * Surface.CompositionScaleY);
    private float Scale => Surface.CompositionScaleX;

    public void Rename(string title)
    {
        Title = title;
        Caption.Text = title;
    }

    /// <summary>A session event, on the UI thread.</summary>
    public void Handle(Event @event)
    {
        switch (@event)
        {
            case Event.ClipboardOffer offer:
                clipboard.OnOffer(offer.Kinds);
                break;
            case Event.Clipboard data:
                clipboard.OnServer(data.Items);
                break;
            case Event.ClipboardRequested:
                clipboard.OnRequested();
                break;
            case Event.Cursor shape:
                cursor.Show(shape);
                touchCursor.Show(shape);
                PlaceCursors();
                break;
            case Event.CursorHidden:
                cursor.Hide();
                touchCursor.Clear();
                break;
            case Event.Layout layout:
                // The Mac keeps the stream for the same pixels, so no new one will draw.
                if (pixels == (layout.PixelWidth, layout.PixelHeight))
                {
                    Settle();
                }

                pixels = (layout.PixelWidth, layout.PixelHeight);
                PlaceCursors();
                break;
        }
    }

    /// <summary>The session ended. The window closes without disconnecting again, unless the user already closed it.</summary>
    public void Ended()
    {
        if (!closed)
        {
            chrome.Close();
            Close();
        }
    }

    public void ToggleFullScreen()
    {
        AppWindow.SetPresenter(FullScreen ? AppWindowPresenterKind.Default : AppWindowPresenterKind.FullScreen);
    }

    private Placement? Place() => Placement.Of(session.Layout, PixelWidth, PixelHeight, Scale);

    // Both cursors follow the picture's placement, which changes with the layout, the window, and the monitor.
    private void PlaceCursors()
    {
        if (Place() is not { } place)
        {
            return;
        }

        cursor.Scale(place.PixelsPerPoint);
        touchScreen.Place(place);
    }

    // Keys go to the Mac while this window is in front and its menu is closed.
    private void Capture() => keyboard.Capturing = active && !menu;

    private void OnMenuOpened(object sender, object e)
    {
        menu = true;
        Capture();
    }

    private void OnMenuClosed(object sender, object e)
    {
        menu = false;
        Capture();
    }

    private void OnActivated(object sender, WindowActivatedEventArgs args)
    {
        var now = args.WindowActivationState != WindowActivationState.Deactivated;

        if (now == active)
        {
            return;
        }

        active = now;
        Capture();

        if (active)
        {
            keyboard.Activated();
            clipboard.Activated();
        }
        else
        {
            keyboard.Deactivated();
            clipboard.Deactivated();
        }

        // An inactive title bar shows its title semi-transparent, as the Windows guidance asks.
        Heading.Opacity = active ? 1 : 0.6;
    }

    // The picture follows the window at once. The Mac's virtual display follows once resizing pauses, since each change makes the Mac redraw.
    private void OnSurfaceChanged()
    {
        Correct();
        Limit();
        Freeze();
        session.Connection.Video.Resize(PixelWidth, PixelHeight, Scale);
        PlaceCursors();
        resizing.Stop();
        resizing.Start();
    }

    // No new stream comes when the size ends up unchanged, so the blur goes at once then.
    private void ResizeDisplay()
    {
        var resized = Surface.ActualWidth > 0 && Surface.ActualHeight > 0
            && sessions.Resize(session, Displays.Mode(Surface.ActualWidth, Surface.ActualHeight, Scale));

        if (!resized)
        {
            Settle();
        }
    }

    // Covers the screen with the picture on it, blurred, until the new stream draws.
    private void Freeze()
    {
        if (settling || Loading.Visibility == Visibility.Visible)
        {
            return;
        }

        settling = true;
        session.Connection.Video.Freeze(blurred => DispatcherQueue.TryEnqueue(() =>
        {
            if (!settling || blurred is null)
            {
                return;
            }

            var bitmap = new WriteableBitmap(blurred.Width, blurred.Height);

            using (var stream = bitmap.PixelBuffer.AsStream())
            {
                stream.Write(blurred.Pixels);
            }

            bitmap.Invalidate();
            thaw.Stop();
            Frozen.Source = bitmap;
            Frozen.Opacity = 1;
        }));
    }

    private void Settle()
    {
        if (settling)
        {
            settling = false;
            thaw.Begin();
        }
    }

    // The client area fits the virtual display below the title bar. Without one, a size that suits the screen is used.
    private void Size(DisplayMode? display)
    {
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Nearest).WorkArea;
        var scale = Displays.Scale(AppWindow);
        var (width, height) = display is { } mode ? ((int)mode.Width, (int)mode.Height) : Displays.Default(area, scale);
        opening = (width, height);
        AppWindow.ResizeClient(new SizeInt32((int)(width * scale), (int)((height + BarHeight) * scale)));
        Center();
    }

    // ResizeClient leaves out the system caption, which the extended content covers too, so the first layout comes out
    // taller than asked. The window is corrected by the measured difference once, so the Mac's display need not follow.
    private void Correct()
    {
        if (opening is not { } target || Surface.ActualWidth == 0)
        {
            return;
        }

        opening = null;
        var width = (int)Math.Round((target.Width - Surface.ActualWidth) * Scale);
        var height = (int)Math.Round((target.Height - Surface.ActualHeight) * Scale);

        if (width != 0 || height != 0)
        {
            AppWindow.Resize(new SizeInt32(AppWindow.Size.Width + width, AppWindow.Size.Height + height));
            Center();
        }
    }

    // The window stops growing where the Mac's display would pass the largest it streams, as Screen Sharing's window
    // does, rather than leaving black bars around a smaller picture. The cap counts the frame and the bar by how much the
    // window is larger than its screen area, so it is measured only while the window is neither full screen nor still
    // laying out a new size. Full screen fills the monitor regardless, and the picture fits it.
    private void Limit()
    {
        if (AppWindow.Presenter is not OverlappedPresenter presenter || Surface.ActualWidth == 0 || Surface.ActualHeight == 0)
        {
            return;
        }

        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Nearest).WorkArea;
        var (width, height) = Displays.Largest(area, Scale);
        presenter.PreferredMaximumWidth = AppWindow.Size.Width + (int)Math.Floor((width - Surface.ActualWidth) * Scale);
        presenter.PreferredMaximumHeight = AppWindow.Size.Height + (int)Math.Floor((height - Surface.ActualHeight) * Scale);
    }

    private void Center()
    {
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Nearest).WorkArea;
        AppWindow.Move(new PointInt32(
            area.X + Math.Max(0, (area.Width - AppWindow.Size.Width) / 2),
            area.Y + Math.Max(0, (area.Height - AppWindow.Size.Height) / 2)));
    }

    // An exception escaping an AppWindow handler makes the windowing layer end the process, so it is logged instead.
    private void OnChanged(AppWindow sender, AppWindowChangedEventArgs args)
    {
        try
        {
            chrome.Follow(args);

            // A monitor of another orientation has another limit. A new size is measured once its layout runs.
            if (args.DidPositionChange && !args.DidSizeChange)
            {
                Limit();
            }

            // In full screen the screen spans both rows, under the title bar's overlay.
            if (args.DidPresenterChange)
            {
                var full = FullScreen;
                keyboard.FullScreen = full;
                Grid.SetRow(Screen, full ? 0 : 1);
                Grid.SetRowSpan(Screen, full ? 2 : 1);
                FullScreenIcon.Glyph = full ? "" : "";
            }
        }
        catch (Exception error)
        {
            Log.Error("Cannot follow a window change", error);
        }
    }

    // The phase names what happened for mouse and pen too: Began is a press and Ended a release.
    private void OnPointer(PointerRoutedEventArgs e, TouchPhase phase)
    {
        var point = e.GetCurrentPoint(Surface);
        chrome.Hover(point.Position, point.IsInContact);

        if (Place() is not { } place)
        {
            return;
        }

        if (phase == TouchPhase.Began)
        {
            momentum.Stop();
        }

        if (e.Pointer.PointerDeviceType == PointerDeviceType.Touch)
        {
            touchScreen.Touch(point, e.GetIntermediatePoints(Surface), phase, place);
        }
        else
        {
            var mac = place.Mac(point.Position);
            touchScreen.Follow(mac);

            var properties = point.Properties;
            var buttons = (byte)((properties.IsLeftButtonPressed ? 1 : 0) | (properties.IsRightButtonPressed ? 2 : 0) | (properties.IsMiddleButtonPressed ? 4 : 0));
            session.Connection.Pointer(buttons, (ushort)mac.X, (ushort)mac.Y);
        }

        // Capture keeps a drag going when it leaves the window.
        if (phase == TouchPhase.Began)
        {
            Screen.CapturePointer(e.Pointer);
        }

        e.Handled = true;
    }

    private void OnPointerEnded(object sender, PointerRoutedEventArgs e)
    {
        if (e.Pointer.PointerDeviceType == PointerDeviceType.Touch && Place() is { } place)
        {
            touchScreen.Touch(e.GetCurrentPoint(Surface), [], TouchPhase.Cancelled, place);
        }
    }

    // A notch is 120 and scrolls the lines the Windows setting says, read each time so a change applies at once. There
    // is no acceleration, as with a wheel on a Mac. Windows counts up and right as positive, the session up and left.
    private void OnWheel(object sender, PointerRoutedEventArgs e)
    {
        momentum.Stop();
        var properties = e.GetCurrentPoint(Surface).Properties;
        var notches = properties.MouseWheelDelta / 120f;
        var points = LineHeight * (float)(Place()?.PointsPerDip ?? 1);

        if (properties.IsHorizontalMouseWheel)
        {
            var lines = -notches * Native.WheelLines(Native.SpiGetWheelScrollChars);
            session.Connection.Wheel(lines * points, 0, lines, 0);
        }
        else
        {
            var lines = notches * Native.WheelLines(Native.SpiGetWheelScrollLines);
            session.Connection.Wheel(0, lines * points, 0, lines);
        }

        e.Handled = true;
    }

    private void OnApps(object sender, RoutedEventArgs e) => session.Connection.Toggle(Dock.Apps);

    private void OnMissionControl(object sender, RoutedEventArgs e) => session.Connection.Toggle(Dock.MissionControl);

    private void OnDesktop(object sender, RoutedEventArgs e) => session.Connection.Toggle(Dock.Desktop);

    private void OnFullScreen(object sender, RoutedEventArgs e) => ToggleFullScreen();

    private void OnShowConnections(object sender, RoutedEventArgs e) => App.Current.ShowConnections();

    private void OnDisconnect(object sender, RoutedEventArgs e) => sessions.Close(session.Host.Id);
}
