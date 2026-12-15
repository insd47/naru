using Microsoft.UI.Dispatching;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Markup;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Animation;
using Windows.Foundation;
using Windows.Graphics;

namespace Naru.Session;

/// <summary>
/// The session window's title bar, which holds the toolbar and becomes an overlay in full screen.
/// </summary>
/// <remarks>
/// <list type="bullet">
/// <item>The whole bar drags the window, except the buttons, whose rectangles pass clicks through. The right edge keeps room for the caption buttons.</item>
/// <item>In full screen it is a bar of buttons that drags nothing. As in Screen Sharing on the Mac, it slides down when the pointer rests at the top edge for half a second, moving the screen down by its height rather than covering it, and hides when the pointer leaves. The screen moves rather than shrinks, since a new size would resize the Mac's display.</item>
/// <item>In full screen the content starts one pixel below the window's top, so a pointer pushed against the edge rests on the window itself and the screen only hears it leave. Leaving and the end of the wait are checked against the system cursor, so a pointer that went to another window or monitor does not count.</item>
/// <item>Both slide with the motion WinUI's own controls use. They move by render transforms, which input follows, since the screen's composition visual already belongs to the touchpad.</item>
/// <item>Call only on the UI thread.</item>
/// </list>
/// </remarks>
internal sealed class Chrome
{
    // How long the pointer rests at the top edge in full screen before the bar slides down, as in Screen Sharing on the Mac
    private static readonly TimeSpan RevealDelay = TimeSpan.FromMilliseconds(500);

    private readonly Window window;
    private readonly Grid bar;
    private readonly FrameworkElement[] buttons;
    private readonly FrameworkElement inset;
    private readonly Slide barSlide = new();
    private readonly Slide screenSlide = new();
    private readonly DispatcherQueueTimer revealing;
    private RectInt32[] passthrough = [];
    private bool applying;
    private bool closed;
    private bool pressed;
    private bool revealed = true;

    public Chrome(Window window, Grid bar, FrameworkElement[] buttons, FrameworkElement inset, UIElement screen)
    {
        this.window = window;
        this.bar = bar;
        this.buttons = buttons;
        this.inset = inset;
        bar.RenderTransform = barSlide.Transform;
        screen.RenderTransform = screenSlide.Transform;

        window.ExtendsContentIntoTitleBar = true;
        window.SetTitleBar(bar);
        // Tall caption buttons match the 48 px bar, so they line up with its buttons.
        window.AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;

        revealing = window.DispatcherQueue.CreateTimer();
        revealing.Interval = RevealDelay;
        revealing.IsRepeating = false;
        revealing.Tick += (_, _) =>
        {
            if (AtTopEdge())
            {
                Reveal(true);
            }
        };

        bar.PointerExited += (_, _) => Reveal(false);
        bar.SizeChanged += (_, _) =>
        {
            Inset();
            Place();
        };
        bar.LayoutUpdated += (_, _) => Passthrough();
        bar.Loaded += (_, _) => window.Content.XamlRoot.Changed += (_, _) => Inset();
    }

    private bool FullScreen => window.AppWindow.Presenter.Kind == AppWindowPresenterKind.FullScreen;

    /// <summary>Follows a change of the window's size or presenter.</summary>
    public void Follow(AppWindowChangedEventArgs args)
    {
        if (args.DidPresenterChange)
        {
            var full = FullScreen;
            window.ExtendsContentIntoTitleBar = !full;
            passthrough = [];

            if (!full)
            {
                window.SetTitleBar(bar);
                window.AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
            }

            bar.Background = full ? (Brush)Application.Current.Resources["AcrylicInAppFillColorDefaultBrush"] : null;
            Reveal(!full);
        }

        // Maximizing changes the caption buttons' size, so the reserved room follows.
        if (args.DidSizeChange || args.DidPresenterChange)
        {
            Inset();
        }
    }

    /// <summary>The pointer moved over the screen. In full screen, resting at the top edge slides the bar down, except mid-drag.</summary>
    public void Hover(Point position, bool pressed)
    {
        this.pressed = pressed;

        if (!FullScreen || revealed)
        {
            return;
        }

        if (position.Y <= 2 && !pressed)
        {
            if (!revealing.IsRunning)
            {
                revealing.Start();
            }
        }
        else
        {
            revealing.Stop();
        }
    }

    /// <summary>The pointer left the screen. In full screen it may have gone onto the window's top row.</summary>
    public void Leave()
    {
        if (FullScreen && !revealed && !pressed && !revealing.IsRunning && AtTopEdge())
        {
            revealing.Start();
        }
    }

    /// <summary>The window is closing. Layout may run once more while it goes away, when its regions can no longer be set.</summary>
    public void Close()
    {
        closed = true;
        revealing.Stop();
    }

    private void Reveal(bool visible)
    {
        revealing.Stop();

        // A menu opened from the overlay keeps it down until it closes.
        if (!visible && (!FullScreen || (window.Content.XamlRoot is { } root && VisualTreeHelper.GetOpenPopupsForXamlRoot(root).Count > 0)))
        {
            return;
        }

        revealed = visible;
        Place();
    }

    // Whether the system cursor is on this window's top two DIPs, with nothing in front of it. A pointer that went on to
    // another window or a monitor above is not.
    private bool AtTopEdge() =>
        window.Content.XamlRoot is { } root
        && Native.GetCursorPos(out var cursor)
        && Native.GetAncestor(Native.WindowFromPoint(cursor), Native.GaRoot) == Microsoft.UI.Win32Interop.GetWindowFromWindowId(window.AppWindow.Id)
        && cursor.Y - window.AppWindow.Position.Y <= 2 * root.RasterizationScale;

    // In full screen the screen sits under the bar, so it moves down by the bar's height while the bar shows, and the
    // bar hides above the window, where it takes no clicks.
    private void Place()
    {
        var hidden = FullScreen && !revealed;

        bar.IsHitTestVisible = !hidden;
        barSlide.To(hidden ? -bar.ActualHeight : 0);
        screenSlide.To(FullScreen && revealed ? bar.ActualHeight : 0);
    }

    // A vertical offset that moves with WinUI's normal control animation, starting from wherever it is.
    private sealed class Slide
    {
        public TranslateTransform Transform { get; } = new();

        private Storyboard? running;
        private double target;

        public void To(double y)
        {
            if (y == target)
            {
                return;
            }

            target = y;

            var resources = Application.Current.Resources;
            var frame = new SplineDoubleKeyFrame
            {
                Value = y,
                KeyTime = (KeyTime)XamlBindingHelper.ConvertValue(typeof(KeyTime), resources["ControlNormalAnimationDuration"]),
                KeySpline = (KeySpline)XamlBindingHelper.ConvertValue(typeof(KeySpline), resources["ControlFastOutSlowInKeySpline"]),
            };
            var animation = new DoubleAnimationUsingKeyFrames();
            animation.KeyFrames.Add(frame);
            Storyboard.SetTarget(animation, Transform);
            Storyboard.SetTargetProperty(animation, nameof(TranslateTransform.Y));

            // The new animation takes over from the old one's current value before the old one lets go.
            var next = new Storyboard();
            next.Children.Add(animation);
            next.Begin();
            running?.Stop();
            running = next;
        }
    }

    // A minimized window reports a scale of 0, and an infinite width throws, so the inset waits for a real scale.
    private void Inset()
    {
        if (closed || window.Content.XamlRoot is not { } root)
        {
            return;
        }

        var width = FullScreen ? 0 : window.AppWindow.TitleBar.RightInset / root.RasterizationScale;

        if (double.IsFinite(width) && width >= 0)
        {
            inset.Width = width;
        }
    }

    // Measured after every layout pass, since the inset, the window size, and full screen all move the buttons without
    // resizing them. Stale rectangles left over the caption buttons would swallow their clicks.
    private void Passthrough()
    {
        if (closed || FullScreen || window.AppWindow.Presenter is OverlappedPresenter { State: OverlappedPresenterState.Minimized } || window.Content.XamlRoot is not { } root)
        {
            return;
        }

        var scale = root.RasterizationScale;
        var rects = buttons
            .Where(element => element.ActualWidth > 0)
            .Select(element =>
            {
                var bounds = element.TransformToVisual(null).TransformBounds(new Rect(0, 0, element.ActualWidth, element.ActualHeight));
                return new RectInt32((int)(bounds.X * scale), (int)(bounds.Y * scale), (int)Math.Ceiling(bounds.Width * scale), (int)Math.Ceiling(bounds.Height * scale));
            })
            .ToArray();

        if (rects.SequenceEqual(passthrough))
        {
            return;
        }

        passthrough = rects;

        // Layout runs inside the window's own size and state changes, where setting regions crashes the windowing
        // layer. They are set once that work returns, with the latest rectangles if several layouts queued up.
        if (applying)
        {
            return;
        }

        applying = true;
        window.DispatcherQueue.TryEnqueue(DispatcherQueuePriority.Low, () =>
        {
            applying = false;

            if (!closed)
            {
                InputNonClientPointerSource.GetForWindowId(window.AppWindow.Id).SetRegionRects(NonClientRegionKind.Passthrough, passthrough);
            }
        });
    }
}
