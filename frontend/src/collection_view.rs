use crate::theme::UiTheme;
use eframe::egui::{
    self, Color32, CornerRadius, Mesh, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2,
};
use std::time::Instant;

const CASE_ASPECT: f32 = 1.0;

#[derive(Clone, Copy, Debug)]
pub struct StageMotion {
    pub progress: f32,
    pub direction: f32,
    pub time: f32,
}

pub fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

pub fn transition_progress(started: Instant, now: Instant) -> f32 {
    let progress = (now.saturating_duration_since(started).as_secs_f32() / 0.24).clamp(0.0, 1.0);
    1.0 - (1.0 - progress).powi(3)
}

pub fn next_collection_index(total: usize, current: usize, delta: i32) -> usize {
    if total == 0 {
        return 0;
    }
    (current.min(total - 1) as i32 + delta).rem_euclid(total as i32) as usize
}

pub fn screenshot_window(count: usize, selected: usize, visible: usize) -> std::ops::Range<usize> {
    if count == 0 || visible == 0 {
        return 0..0;
    }
    let selected = selected.min(count - 1);
    let start = selected
        .saturating_sub(visible / 2)
        .min(count.saturating_sub(visible));
    start..(start + visible).min(count)
}

fn full_texture_uv() -> Rect {
    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0))
}

pub fn draw_stage(
    ui: &egui::Ui,
    rect: Rect,
    title: &str,
    art: Option<&egui::TextureHandle>,
    focused: bool,
    theme: &UiTheme,
    motion: StageMotion,
) -> egui::Response {
    let StageMotion {
        progress,
        direction,
        time,
    } = motion;
    let response = ui.interact(
        rect,
        ui.id().with("collection-showcase-stage"),
        egui::Sense::click(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(14), theme.background);
    draw_abstract_background(ui, rect, theme, time);

    let case_size = (rect.height() * 0.72)
        .min(rect.width() * 0.62)
        .clamp(190.0, 390.0);
    let case_width = case_size;
    let case_height = case_size / CASE_ASPECT;
    let float_y = time.sin() * 4.0;
    let center = Pos2::new(
        rect.center().x - case_width * 0.06,
        rect.center().y + float_y - 4.0,
    );
    let geometry = case_geometry(center, case_width, case_height, progress, direction, time);

    let platform = Rect::from_center_size(
        Pos2::new(center.x + case_width * 0.12, rect.bottom() - 34.0),
        Vec2::new(case_width * 1.65, 54.0),
    );
    painter.add(Shape::convex_polygon(
        ellipse_points(
            platform.center(),
            platform.width() / 2.0,
            platform.height() / 2.0,
            40,
        ),
        with_alpha(theme.surface, 210),
        Stroke::NONE,
    ));
    for ring in 0..3 {
        let expansion = ring as f32 * 13.0;
        painter.add(Shape::convex_polygon(
            ellipse_points(
                platform.center(),
                platform.width() / 2.0 + expansion,
                platform.height() / 2.0 + expansion * 0.22,
                48,
            ),
            Color32::TRANSPARENT,
            Stroke::new(1.0, with_alpha(theme.accent, 90 - ring as u8 * 20)),
        ));
    }

    // Back-to-front face order gives the flat geometry a convincing extruded
    // case silhouette without requiring a depth buffer or another renderer.
    painter.add(Shape::convex_polygon(
        geometry.top.to_vec(),
        with_alpha(theme.surface2, 245),
        Stroke::new(1.0, with_alpha(theme.border, 220)),
    ));
    painter.add(Shape::convex_polygon(
        geometry.side.to_vec(),
        with_alpha(theme.surface, 250),
        Stroke::new(1.0, with_alpha(theme.border, 230)),
    ));
    painter.add(Shape::line_segment(
        [geometry.front[1], geometry.front[2]],
        Stroke::new(2.0, with_alpha(theme.accent, 210)),
    ));

    if let Some(texture) = art {
        paint_texture_quad(ui, texture, geometry.front, progress);
    } else {
        painter.add(Shape::convex_polygon(
            geometry.front.to_vec(),
            with_alpha(theme.surface2, 250),
            Stroke::NONE,
        ));
        let initials: String = title
            .split_whitespace()
            .filter_map(|word| word.chars().next())
            .take(3)
            .collect::<String>()
            .to_uppercase();
        let bounds = Rect::from_points(&geometry.front);
        painter.text(
            bounds.center(),
            egui::Align2::CENTER_CENTER,
            if initials.is_empty() { "?" } else { &initials },
            egui::FontId::proportional((case_width * 0.34).clamp(42.0, 76.0)),
            theme.text.gamma_multiply(progress),
        );
    }

    painter.add(Shape::convex_polygon(
        geometry.front.to_vec(),
        Color32::TRANSPARENT,
        Stroke::new(
            if focused { 3.0 } else { 1.5 },
            with_alpha(
                if focused { theme.accent } else { theme.border },
                (255.0 * progress) as u8,
            ),
        ),
    ));
    painter.rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(1.0, theme.border),
        StrokeKind::Inside,
    );
    response
}

#[derive(Clone, Copy, Debug)]
struct CaseGeometry {
    front: [Pos2; 4],
    side: [Pos2; 4],
    top: [Pos2; 4],
}

fn case_geometry(
    center: Pos2,
    width: f32,
    height: f32,
    progress: f32,
    direction: f32,
    time: f32,
) -> CaseGeometry {
    let slide = (1.0 - progress) * direction * 74.0;
    let yaw = -0.16 + time.sin() * 0.022 + (1.0 - progress) * direction * 0.34;
    let depth = width * (0.085 + yaw.abs() * 0.18);
    let skew = height * 0.025 * yaw.signum();
    let center = Pos2::new(center.x + slide, center.y);
    let left = center.x - width / 2.0;
    let right = center.x + width / 2.0;
    let top = center.y - height / 2.0;
    let bottom = center.y + height / 2.0;
    let front = [
        Pos2::new(left + skew, top),
        Pos2::new(right + skew, top),
        Pos2::new(right, bottom),
        Pos2::new(left, bottom),
    ];
    let offset = Vec2::new(depth, -depth * 0.30);
    CaseGeometry {
        front,
        side: [front[1], front[2], front[2] + offset, front[1] + offset],
        top: [front[0], front[1], front[1] + offset, front[0] + offset],
    }
}

fn paint_texture_quad(ui: &egui::Ui, texture: &egui::TextureHandle, points: [Pos2; 4], alpha: f32) {
    let uv = full_texture_uv();
    let uv_points = [
        uv.left_top(),
        uv.right_top(),
        uv.right_bottom(),
        uv.left_bottom(),
    ];
    let alpha = (alpha * 255.0) as u8;
    let tint = Color32::from_rgba_premultiplied(alpha, alpha, alpha, alpha);
    let mut mesh = Mesh::with_texture(texture.id());
    for (point, uv) in points.into_iter().zip(uv_points) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: point,
            color: tint,
            uv,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    ui.painter().add(mesh);
}

fn draw_abstract_background(ui: &egui::Ui, rect: Rect, theme: &UiTheme, time: f32) {
    let painter = ui.painter();
    let center = Pos2::new(rect.center().x, rect.center().y - rect.height() * 0.05);
    for layer in (0..9).rev() {
        let scale = 0.30 + layer as f32 * 0.11;
        let glow = Rect::from_center_size(
            center,
            Vec2::new(rect.width() * scale, rect.height() * scale * 0.82),
        );
        painter.add(Shape::convex_polygon(
            ellipse_points(glow.center(), glow.width() / 2.0, glow.height() / 2.0, 48),
            with_alpha(theme.accent, 5 + (9 - layer) as u8),
            Stroke::NONE,
        ));
    }

    let horizon = rect.top() + rect.height() * 0.40;
    let vanishing = Pos2::new(rect.center().x, horizon);
    for index in -9..=9 {
        let bottom_x = rect.center().x + index as f32 * rect.width() / 9.0;
        painter.add(Shape::line_segment(
            [vanishing, Pos2::new(bottom_x, rect.bottom())],
            Stroke::new(1.0, with_alpha(theme.border, 52)),
        ));
    }
    for index in 0..9 {
        let t = index as f32 / 8.0;
        let y = horizon + (rect.bottom() - horizon) * t * t;
        painter.add(Shape::line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            Stroke::new(1.0, with_alpha(theme.border, 44)),
        ));
    }

    for index in 0..22 {
        let phase = index as f32 * 2.399;
        let drift = time * (4.0 + index as f32 % 4.0);
        let x = rect.left()
            + ((phase.sin() * 0.5 + 0.5) * rect.width() + drift).rem_euclid(rect.width());
        let y = rect.top()
            + ((phase.cos() * 0.5 + 0.5) * rect.height() - drift * 0.35).rem_euclid(rect.height());
        let radius = 1.0 + index as f32 % 3.0 * 0.45;
        painter.add(Shape::circle_filled(
            Pos2::new(x, y),
            radius,
            with_alpha(theme.accent, 45 + index as u8 % 4 * 18),
        ));
    }
}

fn ellipse_points(center: Pos2, rx: f32, ry: f32, segments: usize) -> Vec<Pos2> {
    (0..segments)
        .map(|index| {
            let angle = index as f32 / segments as f32 * std::f32::consts::TAU;
            Pos2::new(center.x + angle.cos() * rx, center.y + angle.sin() * ry)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_navigation_wraps_and_handles_empty_collections() {
        assert_eq!(next_collection_index(0, 0, 1), 0);
        assert_eq!(next_collection_index(3, 0, -1), 2);
        assert_eq!(next_collection_index(3, 2, 1), 0);
        assert_eq!(next_collection_index(3, 1, 5), 0);
    }

    #[test]
    fn screenshot_window_stays_centered_and_in_bounds() {
        assert_eq!(screenshot_window(0, 0, 5), 0..0);
        assert_eq!(screenshot_window(3, 1, 5), 0..3);
        assert_eq!(screenshot_window(20, 0, 5), 0..5);
        assert_eq!(screenshot_window(20, 10, 5), 8..13);
        assert_eq!(screenshot_window(20, 19, 5), 15..20);
    }

    #[test]
    fn jewel_case_is_square_and_uses_the_full_cover() {
        assert_eq!(CASE_ASPECT, 1.0);
        let uv = full_texture_uv();
        assert_eq!(uv.min, Pos2::new(0.0, 0.0));
        assert_eq!(uv.max, Pos2::new(1.0, 1.0));
    }
}
