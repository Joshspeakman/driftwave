//! Classic resizes from any edge or corner. Windows and Linux take the drag themselves (winit's
//! `drag_resize_window`); macOS can't, so there the window follows the pointer (`App::follow_grip` in main.rs), each
//! step worked out afresh from where the drag began.

use slint::winit_030::winit;

/// The window's frame: x, y, width, height in points, from the bottom left of the main screen, y up (macOS).
pub(crate) type Frame = (f64, f64, f64, f64);

/// Which edges of the window a resize moves.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Edge {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

impl Edge {
    /// "n", "ne", "e", "se", "s", "sw", "w" or "nw".
    pub(crate) fn parse(s: &str) -> Option<Edge> {
        if s.is_empty() || s.chars().any(|c| !"nsew".contains(c)) {
            return None;
        }
        let e = Edge { top: s.contains('n'), bottom: s.contains('s'), left: s.contains('w'), right: s.contains('e') };
        (!(e.top && e.bottom) && !(e.left && e.right)).then_some(e)
    }

    /// Only the side-to-side part, for a window whose height is fixed (Classic without its list, or shaded).
    pub(crate) fn sideways(self) -> Option<Edge> {
        let e = Edge { top: false, bottom: false, ..self };
        (e != Edge::default()).then_some(e)
    }

    pub(crate) fn direction(self) -> winit::window::ResizeDirection {
        use winit::window::ResizeDirection as D;
        match (self.top, self.bottom, self.left, self.right) {
            (true, _, true, _) => D::NorthWest,
            (true, _, _, true) => D::NorthEast,
            (true, ..) => D::North,
            (_, true, true, _) => D::SouthWest,
            (_, true, _, true) => D::SouthEast,
            (_, true, ..) => D::South,
            (_, _, true, _) => D::West,
            _ => D::East,
        }
    }
}

/// A resize of Classic that follows the pointer (macOS): where the pointer was and the window's frame when it was
/// pressed, which edges move, the part of the screen windows may use (macOS keeps them inside it), and the frame
/// last given.
#[derive(Clone, Copy)]
pub(crate) struct Grip {
    pub from: (f64, f64),
    pub frame: Frame,
    pub edge: Edge,
    pub area: Option<Frame>,
    pub last: Frame,
}

impl Grip {
    /// Where macOS really put the window after the last step. If it held the moving top or bottom edge back
    /// (it keeps windows clear of the menu bar, and further down near the camera notch than the screen's usable
    /// area says), that's as far as that edge goes: the next step shrinks the window instead of letting the far
    /// edge be pushed.
    pub(crate) fn learn(&mut self, actual: Frame) {
        let (_, ly, _, lh) = self.last;
        let (ax, ay, aw, ah) = self.area.unwrap_or((0.0, -1e9, 0.0, 2e9));
        let (top, bottom) = (ay + ah, ay);
        let actual_top = actual.1 + actual.3;
        if self.edge.top && actual_top < ly + lh - 0.5 {
            self.area = Some((ax, bottom, aw, actual_top - bottom));
        } else if self.edge.bottom && actual.1 > ly + 0.5 {
            self.area = Some((ax, actual.1, aw, top - actual.1));
        }
    }
}

/// Classic's height, in units of a 275th of the width: the player and visualizer, and the list's minimum when the
/// list shows.
#[derive(Clone, Copy)]
pub(crate) struct Units {
    pub fixed: f32,
    pub min_list: Option<f32>,
}

/// The frame for one step of a drag that has gone `travel` points (y up) since it began. The width scales the whole
/// window (220–1100, as in the .slint) and the height goes to the list: at least its minimum, at most `max_height`
/// and no further than the screen's usable area lets the moving edge go (never cutting into that minimum), or just
/// the panels when the list is hidden. The edges not being dragged stay put, so dragging the top or left edge moves
/// the window as well.
pub(crate) fn resized_frame(grip: &Grip, travel: (f64, f64), units: Units, max_height: Option<f32>) -> Frame {
    let (x0, y0, w0, h0) = grip.frame;
    let e = grip.edge;
    let dw = if e.right { travel.0 } else if e.left { -travel.0 } else { 0.0 };
    let w = (w0 + dw).clamp(220.0, 1100.0);
    let u = w / 275.0;
    let fixed = units.fixed as f64 * u;
    let h = match units.min_list {
        Some(min) => {
            let dh = if e.top { travel.1 } else if e.bottom { -travel.1 } else { 0.0 };
            let low = fixed + min as f64 * u;
            // The moving edge stops at the area's: the top below the menu bar, the bottom above the Dock.
            let room = match grip.area {
                Some((_, ay, _, ah)) if e.top => ay + ah - y0,
                Some((_, ay, _, _)) if e.bottom => y0 + h0 - ay,
                _ => f64::MAX,
            };
            let high = max_height.map_or(f64::MAX, |m| m as f64).min(room).max(low);
            (h0 + dh).clamp(low, high)
        }
        None => fixed,
    };
    let x = if e.left { x0 + w0 - w } else { x0 };
    // y goes up: the bottom stays put while the top moves, otherwise the top does.
    let y = if e.top { y0 } else { y0 + h0 - h };
    (x, y, w, h)
}

/// Whether two frames differ by half a point or more anywhere.
pub(crate) fn differs(a: Frame, b: Frame) -> bool {
    (a.0 - b.0).abs() >= 0.5 || (a.1 - b.1).abs() >= 0.5 || (a.2 - b.2).abs() >= 0.5 || (a.3 - b.3).abs() >= 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: Units = Units { fixed: 206.0, min_list: Some(62.0) };

    fn grip(edge: &str) -> Grip {
        // 550 wide (2 points a unit), 700 tall, its bottom left at (300, 600): the top at 1300, the right at 850.
        let frame = (300.0, 600.0, 550.0, 700.0);
        Grip { from: (0.0, 0.0), frame, edge: Edge::parse(edge).unwrap(), area: None, last: frame }
    }

    #[test]
    fn edges_read_from_their_names() {
        assert_eq!(Edge::parse("ne"), Some(Edge { top: true, right: true, ..Edge::default() }));
        assert_eq!(Edge::parse("sw"), Some(Edge { bottom: true, left: true, ..Edge::default() }));
        assert_eq!(Edge::parse("w"), Some(Edge { left: true, ..Edge::default() }));
        for bad in ["", "ns", "ew", "x", "nse"] {
            assert_eq!(Edge::parse(bad), None, "{bad}");
        }
        assert_eq!(Edge::parse("n").unwrap().sideways(), None);
        assert_eq!(Edge::parse("nw").unwrap().sideways(), Edge::parse("w"));
        assert!(matches!(Edge::parse("nw").unwrap().direction(), winit::window::ResizeDirection::NorthWest));
        assert!(matches!(Edge::parse("s").unwrap().direction(), winit::window::ResizeDirection::South));
    }

    #[test]
    fn the_top_edge_keeps_the_bottom_still() {
        // Up 50 points: 50 taller, the same bottom (y), left and width.
        assert_eq!(resized_frame(&grip("n"), (30.0, 50.0), LIST, None), (300.0, 600.0, 550.0, 750.0));
        // Down 100: 100 shorter.
        assert_eq!(resized_frame(&grip("n"), (0.0, -100.0), LIST, None), (300.0, 600.0, 550.0, 600.0));
    }

    #[test]
    fn the_bottom_edge_keeps_the_top_still() {
        // Down 100 (y goes up, so -100): 100 taller, the bottom 100 lower, the top still at 1300.
        let f = resized_frame(&grip("s"), (0.0, -100.0), LIST, None);
        assert_eq!(f, (300.0, 500.0, 550.0, 800.0));
        assert_eq!(f.1 + f.3, 1300.0);
    }

    #[test]
    fn the_left_edge_keeps_the_right_still() {
        // Left 110 points: 660 wide, the right edge still at 850, the height kept (the list gives way).
        assert_eq!(resized_frame(&grip("w"), (-110.0, 0.0), LIST, None), (190.0, 600.0, 660.0, 700.0));
        // Past the narrowest (220): it stops there, still anchored on the right.
        assert_eq!(resized_frame(&grip("w"), (400.0, 0.0), LIST, None), (630.0, 600.0, 220.0, 700.0));
    }

    #[test]
    fn corners_move_both_edges() {
        // Top-left, up 20 and left 110: 660 wide and 20 taller, the bottom right corner where it was.
        let f = resized_frame(&grip("nw"), (-110.0, 20.0), LIST, None);
        assert_eq!(f, (190.0, 600.0, 660.0, 720.0));
        assert_eq!(f.0 + f.2, 850.0);
    }

    #[test]
    fn the_list_keeps_its_minimum_and_the_screen_its_limit() {
        // The panels (206 units) and the list's minimum (62) at 2 a unit: 536 points at the least.
        assert_eq!(resized_frame(&grip("n"), (0.0, -300.0), LIST, None).3, 536.0);
        // At most the screen's limit...
        assert_eq!(resized_frame(&grip("s"), (0.0, -2000.0), LIST, Some(900.0)).3, 900.0);
        // ...but never below the minimum, even on a short screen.
        assert_eq!(resized_frame(&grip("s"), (0.0, -2000.0), LIST, Some(300.0)).3, 536.0);
    }

    #[test]
    fn edges_stop_at_the_screens_usable_area() {
        // The area: from 100 (above the Dock) to 1290 (below the menu bar).
        let area = Some((0.0, 100.0, 2000.0, 1190.0));
        // The top, dragged up 500: stops at 1290, the bottom still at 600 (690 tall).
        let top = Grip { area, ..grip("n") };
        assert_eq!(resized_frame(&top, (0.0, 500.0), LIST, None), (300.0, 600.0, 550.0, 690.0));
        // The bottom, dragged down 700: stops at 100, the top still at 1300 (1200 tall).
        let bottom = Grip { area, ..grip("s") };
        assert_eq!(resized_frame(&bottom, (0.0, -700.0), LIST, None), (300.0, 100.0, 550.0, 1200.0));
        // Already past it (the top at 1300, above 1290): any step brings the top back inside.
        assert_eq!(resized_frame(&top, (0.0, 0.0), LIST, None).3, 690.0);
    }

    #[test]
    fn an_edge_held_back_by_the_system_stops_there() {
        // The top dragged up 300: asked for 1000 tall (the top at 1600).
        let mut g = grip("n");
        g.last = resized_frame(&g, (0.0, 300.0), LIST, None);
        assert_eq!(g.last, (300.0, 600.0, 550.0, 1000.0));
        // macOS held the top at 1560 and pushed the whole window down 40.
        g.learn((300.0, 560.0, 550.0, 1000.0));
        // The next step keeps the bottom at 600 and stops the top at 1560.
        assert_eq!(resized_frame(&g, (0.0, 300.0), LIST, None), (300.0, 600.0, 550.0, 960.0));
        // The bottom dragged down: held at 150 (pushed up 50).
        let mut g = grip("s");
        g.last = resized_frame(&g, (0.0, -500.0), LIST, None);
        assert_eq!(g.last, (300.0, 100.0, 550.0, 1200.0));
        g.learn((300.0, 150.0, 550.0, 1200.0));
        assert_eq!(resized_frame(&g, (0.0, -500.0), LIST, None), (300.0, 150.0, 550.0, 1150.0));
        // A sideways drag learns nothing from the window moving.
        let mut g = grip("e");
        g.learn((300.0, 650.0, 550.0, 700.0));
        assert!(g.area.is_none());
    }

    #[test]
    fn without_the_list_the_height_is_the_panels() {
        let panels = Units { fixed: 206.0, min_list: None };
        // Wider by 275 (825 points, 3 a unit): 618 tall whatever the pointer's height, the top kept at 1300.
        let f = resized_frame(&grip("e"), (275.0, -500.0), panels, None);
        assert_eq!(f, (300.0, 682.0, 825.0, 618.0));
        assert_eq!(f.1 + f.3, 1300.0);
    }
}
