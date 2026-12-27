//! Vector tray icons for each server state.

use elwindui::core::base::{AffineTransform, Rect, Size};
use elwindui::core::graphics::{
    Brush, Color, FillRule, IconSource, ImageSource, PathBuilder, VectorFill, VectorGroup,
    VectorImageBuilder, VectorNode, VectorPaint, VectorPaintOrder, VectorPathNode,
    VectorShapeRendering,
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayVisualState {
    Starting,
    RunningIdle,
    RunningConnected,
    WaitingApproval,
    Stopped,
    Error,
}

/// Builds a crisp 16x16 sound-wave glyph colored to reflect server state.
pub fn tray_icon(state: TrayVisualState) -> IconSource {
    let primary = match state {
        TrayVisualState::Starting => Color::rgb(130, 140, 155),
        TrayVisualState::RunningIdle => Color::rgb(46, 175, 120),
        TrayVisualState::RunningConnected => Color::rgb(37, 132, 245),
        TrayVisualState::WaitingApproval => Color::rgb(240, 150, 20),
        TrayVisualState::Stopped => Color::rgb(142, 142, 147),
        TrayVisualState::Error => Color::rgb(235, 68, 68),
    };

    let mut bars = PathBuilder::new();
    // Five symmetric vertical sound-wave bars inside a 16x16 logical icon box.
    let geometry: [(f32, f32, f32); 5] = [
        (1.5, 6.0, 4.0),
        (4.3, 3.5, 9.0),
        (7.1, 1.5, 13.0),
        (9.9, 3.5, 9.0),
        (12.7, 6.0, 4.0),
    ];
    for (x, y, h) in geometry {
        bars.add_rect(Rect { x, y, width: 1.8, height: h });
    }

    let mut children = vec![VectorNode::Path(VectorPathNode {
        transform: AffineTransform::identity(),
        path: bars.build().expect("valid tray waveform path"),
        fill: Some(VectorFill {
            paint: VectorPaint::Brush(Brush::Solid(primary)),
            opacity: 1.0,
            rule: FillRule::NonZero,
        }),
        stroke: None,
        paint_order: VectorPaintOrder::default(),
        rendering: VectorShapeRendering::default(),
        visibility: true,
    })];

    if matches!(state, TrayVisualState::WaitingApproval | TrayVisualState::Error) {
        let mut badge = PathBuilder::new();
        badge.add_rect(Rect { x: 11.5, y: 1.0, width: 3.5, height: 3.5 });
        let badge_color = match state {
            TrayVisualState::WaitingApproval => Color::rgb(255, 185, 0),
            _ => Color::rgb(255, 59, 48),
        };
        children.push(VectorNode::Path(VectorPathNode {
            transform: AffineTransform::identity(),
            path: badge.build().expect("valid badge path"),
            fill: Some(VectorFill {
                paint: VectorPaint::Brush(Brush::Solid(badge_color)),
                opacity: 1.0,
                rule: FillRule::NonZero,
            }),
            stroke: None,
            paint_order: VectorPaintOrder::default(),
            rendering: VectorShapeRendering::default(),
            visibility: true,
        }));
    }

    let group = VectorGroup {
        children: Arc::from(children),
        ..VectorGroup::default()
    };
    let vector = VectorImageBuilder::new(
        Size { width: 16.0, height: 16.0 },
        Rect { x: 0.0, y: 0.0, width: 16.0, height: 16.0 },
    )
    .expect("valid tray vector bounds")
    .root(group)
    .finish()
    .expect("valid tray vector icon");

    IconSource::Image(ImageSource::Vector(vector))
}
