use agentorbit_core::AgentRunState;
use tauri::image::Image;

/// Maximum number of individual colored task icons rendered side-by-side
/// in the menu bar before collapsing extras into a `+N` overflow badge.
pub const MAX_TRAY_STATUS_ICONS: usize = 6;
const ICON_HEIGHT: u32 = 44; // 22pt @2x full macOS menu bar height
const SLOT_WIDTH: u32 = 40; // bold 37px badge + 3px spacing (notch-friendly)
const HORIZONTAL_PAD: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrayTaskBadge {
    NeedsInput,
    Running,
    RecentlyDone,
}

impl TrayTaskBadge {
    pub fn from_state(state: AgentRunState, recently_done: bool) -> Option<Self> {
        match state {
            AgentRunState::NeedsInput => Some(Self::NeedsInput),
            AgentRunState::Running => Some(Self::Running),
            _ if recently_done => Some(Self::RecentlyDone),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatusSummary {
    pub visible: Vec<TrayTaskBadge>,
    pub overflow: usize,
}

/// Orders task badges by priority (NeedsInput -> Running -> RecentlyDone)
/// and caps the visible icons to protect menu-bar space (e.g. MacBook notch).
pub fn summarize_tray_badges(mut badges: Vec<TrayTaskBadge>) -> TrayStatusSummary {
    badges.sort();
    if badges.len() <= MAX_TRAY_STATUS_ICONS {
        return TrayStatusSummary {
            visible: badges,
            overflow: 0,
        };
    }
    let visible_count = MAX_TRAY_STATUS_ICONS - 1;
    let overflow = badges.len() - visible_count;
    badges.truncate(visible_count);
    TrayStatusSummary {
        visible: badges,
        overflow,
    }
}

pub struct RenderedTrayIcon {
    pub image: Image<'static>,
    pub is_template: bool,
    pub overflow_title: String,
}

/// Renders a Retina @2x RGBA tray image showing one colored geometric badge
/// per active, waiting, or recently completed task. Falls back to a clean
/// monochrome Orbit glyph when all tasks are idle.
pub fn render_status_icons(summary: &TrayStatusSummary) -> RenderedTrayIcon {
    if summary.visible.is_empty() {
        let (rgba, w, h, is_template) = render_idle_orbit_rgba();
        return RenderedTrayIcon {
            image: Image::new_owned(rgba, w, h),
            is_template,
            overflow_title: String::new(),
        };
    }

    let (rgba, w, h) = render_task_badges_rgba(&summary.visible);
    let overflow_title = if summary.overflow > 0 {
        format!("+{}", summary.overflow)
    } else {
        String::new()
    };

    RenderedTrayIcon {
        image: Image::new_owned(rgba, w, h),
        is_template: false,
        overflow_title,
    }
}

fn render_idle_orbit_rgba() -> (Vec<u8>, u32, u32, bool) {
    let w = ICON_HEIGHT;
    let h = ICON_HEIGHT;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    // High-contrast light Orbit glyph with dark rim: always visible on both
    // dark and light macOS menu bars without relying on template tinting.
    let rim = [12u8, 16, 24, 215];
    let ring_fg = [236u8, 242, 250, 255];
    let core_fg = [100u8, 210, 255, 255];

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;

    draw_disc(&mut buf, w, h, cx, cy, 18.5, rim);
    draw_disc(&mut buf, w, h, cx, cy, 16.5, [28, 36, 48, 235]);
    draw_ring(&mut buf, w, h, cx, cy, 16.5, 11.8, ring_fg);
    draw_disc(&mut buf, w, h, cx, cy, 5.4, core_fg);
    draw_disc(&mut buf, w, h, cx + 10.6, cy - 10.6, 3.8, ring_fg);

    (buf, w, h, false)
}

fn render_task_badges_rgba(badges: &[TrayTaskBadge]) -> (Vec<u8>, u32, u32) {
    let count = badges.len().max(1) as u32;
    let w = (HORIZONTAL_PAD * 2 + count * SLOT_WIDTH).max(ICON_HEIGHT);
    let h = ICON_HEIGHT;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let total_slots_w = count * SLOT_WIDTH;
    let start_x = (w - total_slots_w) as f32 * 0.5;
    let cy = h as f32 * 0.5;

    for (idx, badge) in badges.iter().enumerate() {
        let cx = start_x + idx as f32 * SLOT_WIDTH as f32 + SLOT_WIDTH as f32 * 0.5;
        draw_single_badge(&mut buf, w, h, cx, cy, *badge);
    }

    (buf, w, h)
}

fn draw_single_badge(
    buf: &mut [u8],
    w: u32,
    h: u32,
    cx: f32,
    cy: f32,
    badge: TrayTaskBadge,
) {
    // Subtle dark hairline rim keeps every badge crisp on both light & dark menu bars.
    let rim = [12u8, 16, 24, 195];
    let white = [255u8, 255, 255, 250];

    match badge {
        TrayTaskBadge::NeedsInput => {
            // Amber filled badge with bold white exclamation glyph
            draw_disc(buf, w, h, cx, cy, 18.5, rim);
            draw_disc(buf, w, h, cx, cy, 16.5, [255, 159, 10, 255]);
            draw_capsule(buf, w, h, cx, cy - 8.2, cx, cy + 1.2, 2.4, white);
            draw_disc(buf, w, h, cx, cy + 7.5, 2.6, white);
        }
        TrayTaskBadge::Running => {
            // Cyan/Blue orbital ring with bright active center core
            draw_disc(buf, w, h, cx, cy, 18.5, rim);
            draw_disc(buf, w, h, cx, cy, 16.5, [12, 38, 66, 240]);
            draw_ring(buf, w, h, cx, cy, 16.5, 10.6, [56, 189, 248, 255]);
            draw_disc(buf, w, h, cx, cy, 6.6, [10, 132, 255, 255]);
            draw_disc(buf, w, h, cx, cy, 4.0, [224, 245, 255, 255]);
        }
        TrayTaskBadge::RecentlyDone => {
            // Emerald filled badge with bold white checkmark
            draw_disc(buf, w, h, cx, cy, 18.5, rim);
            draw_disc(buf, w, h, cx, cy, 16.5, [48, 209, 88, 255]);
            draw_capsule(buf, w, h, cx - 7.0, cy + 0.6, cx - 1.8, cy + 5.8, 2.3, white);
            draw_capsule(buf, w, h, cx - 1.8, cy + 5.8, cx + 7.4, cy - 5.4, 2.3, white);
        }
    }
}

fn draw_disc(buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, radius: f32, rgba: [u8; 4]) {
    let min_x = ((cx - radius - 1.5).floor().max(0.0)) as u32;
    let max_x = ((cx + radius + 1.5).ceil().min((w - 1) as f32)) as u32;
    let min_y = ((cy - radius - 1.5).floor().max(0.0)) as u32;
    let max_y = ((cy + radius + 1.5).ceil().min((h - 1) as f32)) as u32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, w, x, y, rgba, cov);
            }
        }
    }
}

fn draw_ring(
    buf: &mut [u8],
    w: u32,
    h: u32,
    cx: f32,
    cy: f32,
    outer_r: f32,
    inner_r: f32,
    rgba: [u8; 4],
) {
    let min_x = ((cx - outer_r - 1.5).floor().max(0.0)) as u32;
    let max_x = ((cx + outer_r + 1.5).ceil().min((w - 1) as f32)) as u32;
    let min_y = ((cy - outer_r - 1.5).floor().max(0.0)) as u32;
    let max_y = ((cy + outer_r + 1.5).ceil().min((h - 1) as f32)) as u32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let outer_cov = (outer_r + 0.5 - dist).clamp(0.0, 1.0);
            let inner_cov = (dist - (inner_r - 0.5)).clamp(0.0, 1.0);
            let cov = outer_cov.min(inner_cov);
            if cov > 0.0 {
                blend_pixel(buf, w, x, y, rgba, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_capsule(
    buf: &mut [u8],
    w: u32,
    h: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    half_w: f32,
    rgba: [u8; 4],
) {
    let min_x = (x0.min(x1) - half_w - 1.5).floor().max(0.0) as u32;
    let max_x = (x0.max(x1) + half_w + 1.5).ceil().min((w - 1) as f32) as u32;
    let min_y = (y0.min(y1) - half_w - 1.5).floor().max(0.0) as u32;
    let max_y = (y0.max(y1) + half_w + 1.5).ceil().min((h - 1) as f32) as u32;

    let vx = x1 - x0;
    let vy = y1 - y0;
    let len_sq = vx * vx + vy * vy;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let t = if len_sq > 0.0001 {
                (((px - x0) * vx + (py - y0) * vy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let proj_x = x0 + t * vx;
            let proj_y = y0 + t * vy;
            let dx = px - proj_x;
            let dy = py - proj_y;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (half_w + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, w, x, y, rgba, cov);
            }
        }
    }
}

fn blend_pixel(buf: &mut [u8], w: u32, x: u32, y: u32, rgba: [u8; 4], coverage: f32) {
    let idx = ((y * w + x) * 4) as usize;
    let src_a = (rgba[3] as f32 / 255.0) * coverage;
    if src_a <= 0.0 {
        return;
    }
    let dst_a = buf[idx + 3] as f32 / 255.0;
    let out_a = src_a + dst_a * (1.0 - src_a);
    if out_a <= 0.0001 {
        return;
    }

    for c in 0..3 {
        let src_c = rgba[c] as f32 / 255.0;
        let dst_c = buf[idx + c] as f32 / 255.0;
        let out_c = (src_c * src_a + dst_c * dst_a * (1.0 - src_a)) / out_a;
        buf[idx + c] = (out_c * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_and_sorts_by_priority_with_cap() {
        let input = vec![
            TrayTaskBadge::RecentlyDone,
            TrayTaskBadge::Running,
            TrayTaskBadge::NeedsInput,
            TrayTaskBadge::Running,
            TrayTaskBadge::RecentlyDone,
            TrayTaskBadge::NeedsInput,
            TrayTaskBadge::Running,
        ];
        let summary = summarize_tray_badges(input);
        assert_eq!(summary.visible.len(), MAX_TRAY_STATUS_ICONS - 1);
        assert_eq!(summary.overflow, 2);
        assert_eq!(summary.visible[0], TrayTaskBadge::NeedsInput);
        assert_eq!(summary.visible[1], TrayTaskBadge::NeedsInput);
        assert_eq!(summary.visible[2], TrayTaskBadge::Running);
    }

    #[test]
    fn renders_distinct_colored_pixels_for_active_badges() {
        let summary = summarize_tray_badges(vec![
            TrayTaskBadge::NeedsInput,
            TrayTaskBadge::Running,
            TrayTaskBadge::RecentlyDone,
        ]);
        let rendered = render_status_icons(&summary);
        assert!(!rendered.is_template);
        assert!(rendered.overflow_title.is_empty());
        assert_eq!(rendered.image.height(), ICON_HEIGHT);
        assert_eq!(rendered.image.width(), HORIZONTAL_PAD * 2 + 3 * SLOT_WIDTH);

        let pixels = rendered.image.rgba();
        let has_amber = pixels
            .chunks_exact(4)
            .any(|p| p[3] > 200 && p[0] > 220 && p[1] > 130 && p[2] < 40);
        let has_cyan = pixels
            .chunks_exact(4)
            .any(|p| p[3] > 200 && p[2] > 200 && p[1] > 150 && p[0] < 90);
        let has_green = pixels
            .chunks_exact(4)
            .any(|p| p[3] > 200 && p[1] > 180 && p[0] < 80 && p[2] < 110);

        assert!(has_amber, "expected amber pixels for NeedsInput");
        assert!(has_cyan, "expected cyan/blue pixels for Running");
        assert!(has_green, "expected emerald pixels for RecentlyDone");
    }

    #[test]
    fn renders_idle_orbit_glyph_when_no_tasks_active() {
        let summary = summarize_tray_badges(Vec::new());
        let rendered = render_status_icons(&summary);
        assert_eq!(rendered.image.width(), ICON_HEIGHT);
        assert_eq!(rendered.image.height(), ICON_HEIGHT);
        assert!(rendered.overflow_title.is_empty());
        let non_empty = rendered
            .image
            .rgba()
            .chunks_exact(4)
            .filter(|p| p[3] > 100)
            .count();
        assert!(non_empty > 40);
    }
}
