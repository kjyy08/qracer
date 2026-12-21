use qracer_core::adapter::{Bounds, WindowPoint};

fn clip(rect: &Bounds, to: &Bounds) -> Option<Bounds> {
    let x = rect.x.max(to.x);
    let y = rect.y.max(to.y);
    let right = (rect.x + rect.w).min(to.x + to.w);
    let bottom = (rect.y + rect.h).min(to.y + to.h);
    (right > x && bottom > y).then_some(Bounds {
        x,
        y,
        w: right - x,
        h: bottom - y,
    })
}

fn inside(rect: &Bounds, x: f64, y: f64) -> bool {
    x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h
}

pub fn visible_area(window: &Bounds, screens: &[Bounds], covers: &[Bounds]) -> f64 {
    let screens: Vec<Bounds> = screens.iter().filter_map(|s| clip(s, window)).collect();
    let covers: Vec<Bounds> = covers.iter().filter_map(|c| clip(c, window)).collect();
    let mut xs = vec![window.x, window.x + window.w];
    let mut ys = vec![window.y, window.y + window.h];
    for rect in screens.iter().chain(&covers) {
        xs.extend([rect.x, rect.x + rect.w]);
        ys.extend([rect.y, rect.y + rect.h]);
    }
    for edges in [&mut xs, &mut ys] {
        edges.sort_by(f64::total_cmp);
        edges.dedup();
    }
    let mut area = 0.0;
    for x in xs.windows(2) {
        for y in ys.windows(2) {
            let (cx, cy) = ((x[0] + x[1]) / 2.0, (y[0] + y[1]) / 2.0);
            if screens.iter().any(|s| inside(s, cx, cy))
                && !covers.iter().any(|c| inside(c, cx, cy))
            {
                area += (x[1] - x[0]) * (y[1] - y[0]);
            }
        }
    }
    area
}

pub fn global_point(window: &Bounds, at: WindowPoint) -> WindowPoint {
    WindowPoint {
        x: window.x + at.x,
        y: window.y + at.y,
    }
}

pub fn on_display(point: WindowPoint, screens: &[Bounds]) -> bool {
    screens.iter().any(|s| inside(s, point.x, point.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Bounds {
        Bounds { x, y, w, h }
    }

    #[test]
    fn visible_area_subtracts_covers_and_off_screen_parts() {
        let screen = [rect(0.0, 0.0, 1000.0, 800.0)];
        let window = rect(100.0, 100.0, 200.0, 100.0);
        assert_eq!(visible_area(&window, &screen, &[]), 20_000.0);
        let half = rect(100.0, 100.0, 100.0, 100.0);
        assert_eq!(visible_area(&window, &screen, &[half]), 10_000.0);
        let overlapping = [half, rect(150.0, 100.0, 100.0, 100.0)];
        assert_eq!(visible_area(&window, &screen, &overlapping), 5_000.0);
        let all = rect(0.0, 0.0, 1000.0, 800.0);
        assert_eq!(visible_area(&window, &screen, &[all]), 0.0);
        let off = rect(950.0, 100.0, 200.0, 100.0);
        assert_eq!(visible_area(&off, &screen, &[]), 5_000.0);
        assert_eq!(visible_area(&window, &[], &[]), 0.0);
    }

    fn point(x: f64, y: f64) -> WindowPoint {
        WindowPoint { x, y }
    }

    #[test]
    fn window_points_land_on_the_display_under_them() {
        let screens = [
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(-1920.0, -200.0, 1920.0, 1200.0),
            rect(1920.0, 300.0, 1440.0, 900.0),
        ];
        let left = rect(-1441.0, 192.0, 1280.0, 800.0);
        let at = global_point(&left, point(1010.0, 268.0));
        assert_eq!(at, point(-431.0, 460.0));
        assert!(on_display(at, &screens));
        let tall = global_point(&rect(-1000.0, -150.0, 400.0, 300.0), point(10.0, 10.0));
        assert!(
            on_display(tall, &screens),
            "above the main display, on the taller left one"
        );
        let lower = global_point(&rect(2000.0, 1180.0, 400.0, 300.0), point(10.0, 40.0));
        assert!(
            !on_display(lower, &screens),
            "below the shorter right display"
        );
        assert!(on_display(point(1920.0, 300.0), &screens));
        assert!(!on_display(point(1920.0, 299.0), &screens));
    }

    #[test]
    fn retina_shot_pixels_map_through_window_points_to_the_display() {
        let screens = [
            rect(0.0, 0.0, 1512.0, 982.0),
            rect(-1920.0, 0.0, 1920.0, 1080.0),
        ];
        let window = rect(-1800.0, 100.0, 600.0, 400.0);
        let scale = 2.0;
        let (px, py) = (1100.0, 700.0);
        let at = point(px / scale, py / scale);
        assert_eq!(global_point(&window, at), point(-1250.0, 450.0));
        assert!(on_display(global_point(&window, at), &screens));
    }
}
