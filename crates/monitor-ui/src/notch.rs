#![allow(dead_code)]

pub const COMPACT: Size = Size {
    width: 8.0,
    height: 180.0,
};
pub const EXPANDED: Size = Size {
    width: 420.0,
    height: 560.0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformTarget {
    Macos,
    Windows,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopSession {
    AppKit,
    Win32,
    X11,
    GnomeWayland,
    KdeWayland,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerTracking {
    None,
    Global,
    Surface,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlatformContract {
    pub compact: Size,
    pub expanded: Size,
    pub right_anchored: bool,
    /// Every certified platform honours the operator's vertical anchor instead
    /// of hardcoding a centred frame.
    pub anchor_selectable: bool,
    pub hover_expands: bool,
    pub immediate_visual_collapse: bool,
    pub native_frame_cleanup: bool,
    pub focus_preserving: bool,
    pub topmost: bool,
    pub active_workspace: bool,
    pub dpi_aware: bool,
    pub monitor_fallback: bool,
    pub requires_layer_shell: bool,
    pub pointer_tracking: PointerTracking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedSession {
    pub code: &'static str,
    pub message: &'static str,
    pub tray_only_fallback: bool,
}

const FULL_NATIVE_CONTRACT: PlatformContract = PlatformContract {
    compact: COMPACT,
    expanded: EXPANDED,
    right_anchored: true,
    anchor_selectable: true,
    hover_expands: true,
    immediate_visual_collapse: true,
    native_frame_cleanup: true,
    focus_preserving: true,
    topmost: true,
    active_workspace: true,
    dpi_aware: true,
    monitor_fallback: true,
    requires_layer_shell: false,
    pointer_tracking: PointerTracking::Global,
};

pub fn platform_contract(
    target: PlatformTarget,
    session: DesktopSession,
) -> Result<PlatformContract, UnsupportedSession> {
    match (target, session) {
        (PlatformTarget::Macos, DesktopSession::AppKit) => Ok(FULL_NATIVE_CONTRACT),
        (PlatformTarget::Windows, DesktopSession::Win32)
        | (PlatformTarget::Linux, DesktopSession::X11) => Ok(FULL_NATIVE_CONTRACT),
        (PlatformTarget::Linux, DesktopSession::KdeWayland) => Ok(PlatformContract {
            requires_layer_shell: true,
            pointer_tracking: PointerTracking::Surface,
            ..FULL_NATIVE_CONTRACT
        }),
        (PlatformTarget::Linux, DesktopSession::GnomeWayland) => Err(UnsupportedSession {
            code: "parity_unsupported",
            message: "GNOME Wayland does not expose the layer-shell and global pointer contracts required by the notch",
            tray_only_fallback: false,
        }),
        _ => Err(UnsupportedSession {
            code: "parity_unsupported",
            message: "desktop target and session combination cannot satisfy native notch parity",
            tray_only_fallback: false,
        }),
    }
}

/// Which native mechanism drives notch hover expand/collapse for a session.
/// KDE Wayland maps the layer surface through gtk-layer-shell, so the GTK
/// toplevel must be resized directly with a geometry-hints minimum clamp;
/// WebKitGTK's natural minimum width (99px) otherwise pins the compact
/// collapse and the surface never returns to 8x180.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeBackend {
    /// The compositor maps a normal toplevel: set_position + set_size suffice.
    MappedWindow,
    /// The surface is a layer-shell overlay: clamp the toplevel minimum with
    /// geometry hints, then resize the GTK window and webview child together.
    GtkLayerSurface,
    /// The session cannot honor the notch contract at all.
    Unsupported,
}

pub fn resize_backend(session: DesktopSession) -> ResizeBackend {
    match session {
        DesktopSession::AppKit | DesktopSession::Win32 | DesktopSession::X11 => {
            ResizeBackend::MappedWindow
        }
        DesktopSession::KdeWayland => ResizeBackend::GtkLayerSurface,
        DesktopSession::GnomeWayland | DesktopSession::Unknown => ResizeBackend::Unsupported,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

/// Where the notch sits vertically inside its display. Horizontal docking is
/// always the right edge; only this axis is user-selectable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerticalAnchor {
    Top,
    #[default]
    Middle,
    Bottom,
}

impl VerticalAnchor {
    /// Stable wire token shared with the frontend setting and the settings
    /// store, so a persisted value survives without a translation table.
    pub fn as_str(self) -> &'static str {
        match self {
            VerticalAnchor::Top => "top",
            VerticalAnchor::Middle => "middle",
            VerticalAnchor::Bottom => "bottom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "top" => Some(VerticalAnchor::Top),
            "middle" => Some(VerticalAnchor::Middle),
            "bottom" => Some(VerticalAnchor::Bottom),
            _ => None,
        }
    }
}

pub fn frame_for_size(frame: Rect, size: Size) -> Rect {
    frame_for_size_anchored(frame, size, VerticalAnchor::Middle)
}

/// Right-docked placement for `size`, with the vertical inset selected by the
/// operator's notch position setting. Kept pure so every platform shares one
/// anchoring rule.
pub fn frame_for_size_anchored(frame: Rect, size: Size, anchor: VerticalAnchor) -> Rect {
    Rect {
        x: frame.x + frame.width - size.width,
        y: match anchor {
            VerticalAnchor::Top => frame.y,
            VerticalAnchor::Middle => frame.y + (frame.height - size.height) / 2.0,
            VerticalAnchor::Bottom => frame.y + frame.height - size.height,
        },
        width: size.width,
        height: size.height,
    }
}

pub fn frame_on_display(display: Rect, size: Size, anchor: VerticalAnchor) -> Rect {
    let frame = frame_for_size_anchored(display, size, anchor);
    Rect {
        x: frame.x.max(display.x),
        y: frame.y.clamp(
            display.y,
            (display.y + display.height - size.height).max(display.y),
        ),
        ..frame
    }
}

pub fn physical_origin(
    display: Rect,
    size: Size,
    anchor: VerticalAnchor,
    scale_factor: f64,
) -> (f64, f64) {
    let frame = frame_on_display(display, size, anchor);
    (frame.x * scale_factor, frame.y * scale_factor)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorId(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub id: MonitorId,
    pub primary: bool,
}

pub fn choose_monitor(configured: Option<&MonitorId>, monitors: &[Monitor]) -> Option<usize> {
    configured
        .and_then(|configured| {
            monitors
                .iter()
                .position(|monitor| &monitor.id == configured)
        })
        .or_else(|| monitors.iter().position(|monitor| monitor.primary))
        .or_else(|| (!monitors.is_empty()).then_some(0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollapseState {
    pub expanded: bool,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupToken {
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerExit {
    pub visual: CollapseState,
    pub cleanup: CleanupToken,
}

pub fn pointer_exit(state: CollapseState) -> PointerExit {
    let generation = state.generation.wrapping_add(1);
    PointerExit {
        visual: CollapseState {
            expanded: false,
            generation,
        },
        cleanup: CleanupToken { generation },
    }
}

pub fn pointer_enter(state: CollapseState) -> CollapseState {
    CollapseState {
        expanded: true,
        generation: state.generation.wrapping_add(1),
    }
}

pub fn cleanup_is_current(token: CleanupToken, state: CollapseState) -> bool {
    token.generation == state.generation && !state.expanded
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct LocalPoint {
    pub x: f64,
    pub y: f64,
}

pub fn rects_overlap(rect: &Rect, display: &Rect) -> bool {
    rect.x < display.x + display.width
        && rect.x + rect.width > display.x
        && rect.y < display.y + display.height
        && rect.y + rect.height > display.y
}

pub fn screen_rect_touches_display(rect: &Rect, displays: &[Rect]) -> bool {
    displays.iter().any(|display| rects_overlap(rect, display))
}

pub fn notch_is_right_anchored_on_display(
    notch_rect: &Rect,
    display: &Rect,
    tolerance: f64,
) -> bool {
    let expected_x = display.x + display.width - notch_rect.width;
    (notch_rect.x - expected_x).abs() <= tolerance
}

pub fn notch_is_right_anchored_any_display(
    notch_rect: &Rect,
    displays: &[Rect],
    tolerance: f64,
) -> bool {
    displays.iter().any(|display| {
        rects_overlap(notch_rect, display)
            && notch_is_right_anchored_on_display(notch_rect, display, tolerance)
    })
}

pub const EDGE_CORRIDOR_WIDTH: f64 = 480.0;
pub const EDGE_CORRIDOR_VERTICAL_SLACK: f64 = 48.0;

/// AppKit and the DOM use opposite vertical scroll signs: a positive
/// `NSEvent.deltaY` means the content moved down, i.e. the user scrolled up,
/// while a positive DOM `deltaY` means the user scrolled down. The notch page
/// logic is written against the DOM convention, so the native delta is negated
/// here at the boundary instead of teaching the surface two sign systems.
pub fn dom_scroll_delta_y(appkit_delta_y: f64) -> f64 {
    -appkit_delta_y
}

/// Line-based wheels report small integral deltas; precise devices (trackpads)
/// report their own pixel travel. Normalising the non-precise case keeps one
/// mouse notch and one trackpad flick worth roughly the same page travel.
pub fn normalise_notch_scroll_delta(appkit_delta_y: f64, precise: bool) -> f64 {
    if !appkit_delta_y.is_finite() {
        return 0.0;
    }
    let pixels = if precise {
        appkit_delta_y
    } else {
        appkit_delta_y * 16.0
    };
    dom_scroll_delta_y(pixels)
}

pub fn cursor_within_edge_corridor(display: &Rect, cursor: &CursorPoint, panel: &Rect) -> bool {
    let top = (panel.y - EDGE_CORRIDOR_VERTICAL_SLACK).max(display.y);
    let bottom =
        (panel.y + panel.height + EDGE_CORRIDOR_VERTICAL_SLACK).min(display.y + display.height);
    cursor.x >= display.x + display.width - EDGE_CORRIDOR_WIDTH
        && cursor.x <= display.x + display.width
        && cursor.y >= top
        && cursor.y <= bottom
}

pub fn cursor_within(rect: &Rect, cursor: &CursorPoint) -> bool {
    cursor.x >= rect.x
        && cursor.x <= rect.x + rect.width
        && cursor.y >= rect.y
        && cursor.y <= rect.y + rect.height
}

pub fn hover_cursor_inside(
    panel: &Rect,
    panel_display: Option<&Rect>,
    cursor: &CursorPoint,
    panel_open: bool,
) -> bool {
    cursor_within(panel, cursor)
        || panel_open
            && panel_display
                .is_some_and(|display| cursor_within_edge_corridor(display, cursor, panel))
}

pub fn cursor_to_window_local(window: &Rect, cursor: &CursorPoint) -> Option<LocalPoint> {
    cursor_within(window, cursor).then_some(LocalPoint {
        x: cursor.x - window.x,
        y: window.y + window.height - cursor.y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_matrix() {
        let frames = [
            Rect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            Rect {
                x: 1920.0,
                y: -200.0,
                width: 1728.0,
                height: 1117.0,
            },
        ];
        assert_eq!(
            COMPACT,
            Size {
                width: 8.0,
                height: 180.0
            }
        );
        assert_eq!(
            EXPANDED,
            Size {
                width: 420.0,
                height: 560.0
            }
        );
        for frame in frames {
            for size in [COMPACT, EXPANDED] {
                let resized = frame_for_size(frame, size);
                assert_eq!(resized.x + resized.width, frame.x + frame.width);
                assert_eq!(
                    resized.y + resized.height / 2.0,
                    frame.y + frame.height / 2.0
                );
            }
        }
    }

    #[test]
    fn vertical_anchor_selects_top_middle_or_bottom_while_docking_right() {
        let display = Rect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let size = Size {
            width: 420.0,
            height: 560.0,
        };

        let top = frame_for_size_anchored(display, size, VerticalAnchor::Top);
        let middle = frame_for_size_anchored(display, size, VerticalAnchor::Middle);
        let bottom = frame_for_size_anchored(display, size, VerticalAnchor::Bottom);

        assert_eq!((top.x, top.y), (1500.0, 0.0));
        assert_eq!((middle.x, middle.y), (1500.0, 260.0));
        assert_eq!((bottom.x, bottom.y), (1500.0, 520.0));
        // Horizontal docking is identical for every anchor.
        for frame in [top, middle, bottom] {
            assert_eq!(frame.x + frame.width, display.x + display.width);
        }
        // The default anchor reproduces the historic centred placement.
        assert_eq!(frame_for_size(display, size), middle);
    }

    #[test]
    fn anchored_placement_stays_inside_the_display() {
        // A display shorter than the expanded island must still yield an origin
        // the window manager can honour: clamping keeps every anchor in range.
        let display = Rect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 480.0,
        };
        let size = EXPANDED;
        for anchor in [
            VerticalAnchor::Top,
            VerticalAnchor::Middle,
            VerticalAnchor::Bottom,
        ] {
            let frame = frame_on_display(display, size, anchor);
            assert!(frame.y >= display.y);
            assert!(frame.y <= display.y + display.height);
            assert!(frame.x >= display.x);
            assert_eq!(frame.x + frame.width, display.x + display.width);
        }
    }

    #[test]
    fn vertical_anchor_wire_tokens_round_trip() {
        for anchor in [
            VerticalAnchor::Top,
            VerticalAnchor::Middle,
            VerticalAnchor::Bottom,
        ] {
            assert_eq!(VerticalAnchor::parse(anchor.as_str()), Some(anchor));
        }
        assert_eq!(VerticalAnchor::parse("center"), None);
        assert_eq!(VerticalAnchor::default(), VerticalAnchor::Middle);
    }

    #[test]
    fn removed_monitor_falls_back_to_primary() {
        let monitors = [
            Monitor {
                id: MonitorId("primary".into()),
                primary: true,
            },
            Monitor {
                id: MonitorId("projector".into()),
                primary: false,
            },
        ];
        assert_eq!(
            choose_monitor(Some(&MonitorId("removed".into())), &monitors),
            Some(0)
        );
        assert_eq!(
            choose_monitor(Some(&MonitorId("projector".into())), &monitors),
            Some(1)
        );
    }

    #[test]
    fn pointer_exit_collapses_before_native_cleanup() {
        let exit = pointer_exit(CollapseState {
            expanded: true,
            generation: 4,
        });
        assert_eq!(
            exit.visual,
            CollapseState {
                expanded: false,
                generation: 5
            }
        );
        assert_eq!(exit.cleanup, CleanupToken { generation: 5 });
        assert!(cleanup_is_current(exit.cleanup, exit.visual));
        assert!(!cleanup_is_current(
            exit.cleanup,
            pointer_enter(exit.visual)
        ));
    }

    #[test]
    fn certified_target_session_matrix_requires_full_notch_parity() {
        let certified = [
            (PlatformTarget::Macos, DesktopSession::AppKit),
            (PlatformTarget::Windows, DesktopSession::Win32),
            (PlatformTarget::Linux, DesktopSession::X11),
            (PlatformTarget::Linux, DesktopSession::KdeWayland),
        ];

        for (target, session) in certified {
            let contract = platform_contract(target, session).expect("certified session contract");
            assert_eq!(contract.compact, COMPACT);
            assert_eq!(contract.expanded, EXPANDED);
            assert!(contract.right_anchored);
            assert!(contract.anchor_selectable);
            assert!(contract.hover_expands);
            assert!(contract.immediate_visual_collapse);
            assert!(contract.native_frame_cleanup);
            assert!(contract.focus_preserving);
            assert!(contract.topmost);
            assert!(contract.active_workspace);
            assert!(contract.dpi_aware);
            assert!(contract.monitor_fallback);
            assert_ne!(contract.pointer_tracking, PointerTracking::None);
        }
    }

    #[test]
    fn unsupported_or_mismatched_sessions_fail_with_parity_unsupported() {
        for (target, session) in [
            (PlatformTarget::Macos, DesktopSession::Win32),
            (PlatformTarget::Windows, DesktopSession::X11),
            (PlatformTarget::Linux, DesktopSession::Unknown),
        ] {
            let error = platform_contract(target, session).expect_err("session must be rejected");
            assert_eq!(error.code, "parity_unsupported");
            assert!(!error.tray_only_fallback);
            assert!(!error.message.is_empty());
        }
    }

    #[test]
    fn gnome_wayland_is_explicitly_unsupported_without_a_tray_fallback() {
        let error = platform_contract(PlatformTarget::Linux, DesktopSession::GnomeWayland)
            .expect_err("GNOME Wayland cannot satisfy layer-shell and global pointer parity");
        assert_eq!(error.code, "parity_unsupported");
        assert!(!error.tray_only_fallback);
    }

    #[test]
    fn kde_wayland_requires_layer_shell_and_surface_pointer_tracking() {
        let contract = platform_contract(PlatformTarget::Linux, DesktopSession::KdeWayland)
            .expect("KDE Wayland adapter contract");
        assert!(contract.requires_layer_shell);
        assert_eq!(contract.pointer_tracking, PointerTracking::Surface);
    }

    #[test]
    fn kde_wayland_uses_native_layer_surface_resize() {
        assert_eq!(
            resize_backend(DesktopSession::KdeWayland),
            ResizeBackend::GtkLayerSurface
        );
        assert_eq!(
            resize_backend(DesktopSession::X11),
            ResizeBackend::MappedWindow
        );
        assert_eq!(
            resize_backend(DesktopSession::GnomeWayland),
            ResizeBackend::Unsupported
        );
    }

    #[test]
    fn right_anchored_detection_detects_stranded_center_window() {
        let display = Rect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let docked_compact = Rect {
            x: 1920.0 - 8.0,
            y: (1080.0 - 180.0) / 2.0,
            width: 8.0,
            height: 180.0,
        };
        // Docked at right edge
        assert!(notch_is_right_anchored_on_display(
            &docked_compact,
            &display,
            2.0
        ));
        assert!(notch_is_right_anchored_any_display(
            &docked_compact,
            &[display],
            2.0
        ));

        // Stranded in center (e.g. after display resize from 3840 to 1920 or offset drift)
        let stranded_center = Rect {
            x: 960.0,
            y: (1080.0 - 180.0) / 2.0,
            width: 8.0,
            height: 180.0,
        };
        // Touches display is true because it's inside the display!
        assert!(screen_rect_touches_display(&stranded_center, &[display]));
        // BUT it is NOT right anchored!
        assert!(!notch_is_right_anchored_on_display(
            &stranded_center,
            &display,
            2.0
        ));
        assert!(!notch_is_right_anchored_any_display(
            &stranded_center,
            &[display],
            2.0
        ));
    }

    /// AppKit reports a positive delta when the user scrolls up, but the DOM
    /// convention the surface is written against is positive-is-down. Sending
    /// the AppKit sign straight through inverted the notch column.
    #[test]
    fn appkit_scroll_sign_is_flipped_into_dom_convention() {
        assert_eq!(dom_scroll_delta_y(4.0), -4.0);
        assert_eq!(dom_scroll_delta_y(-4.0), 4.0);
        assert_eq!(dom_scroll_delta_y(0.0), 0.0);
        // Scrolling up (AppKit positive) must page backwards, i.e. negative.
        assert!(normalise_notch_scroll_delta(3.0, false) < 0.0);
        assert!(normalise_notch_scroll_delta(-3.0, false) > 0.0);
    }

    #[test]
    fn line_wheels_are_scaled_and_precise_deltas_pass_through() {
        // One line notch is 16px of logical travel; a trackpad delta is already
        // pixels. Both are flipped to the DOM sign after scaling.
        assert_eq!(normalise_notch_scroll_delta(1.0, false), -16.0);
        assert_eq!(normalise_notch_scroll_delta(12.5, true), -12.5);
        // Non-finite input must not reach the page math.
        assert_eq!(normalise_notch_scroll_delta(f64::NAN, true), 0.0);
        assert_eq!(normalise_notch_scroll_delta(f64::INFINITY, false), 0.0);
    }
}
