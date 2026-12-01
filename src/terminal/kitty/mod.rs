//! Kitty 图形协议（实现已迁到 `vt` crate，这里只保留 GUI 侧的布局与图集）。

pub use vt::kitty::{
    Action, Animation, Background, CollectingSink, Command, CompositionMode, ControlPairs,
    DEFAULT_GAP_MS, DecodedImage, DeleteTarget, ExecutionError, Format, Frame, ImageId, ImageStore,
    IncompletePlacement, KittyGraphicsScanner, Medium, MediumPolicy, Placement, PlacementKey,
    PlacementLocation, Quiet, ReplySink, Response, VirtualPlacement,
};
pub use vt::kitty::{
    animation, clipboard, command, dnd, exec, image, replay, scanner, storage, unicode,
};

// 只有 GUI 需要：`CellMetrics` / `Viewport` / `plan`（布局计算）与
// `ImageCache` / `to_render_image` / `paint_images`（GPU 图集）。
pub mod render;
pub use render::{
    AnimationClock, CellMetrics, ImageCache, PlacedImage, PlaceholderCell, SourceRect, Viewport,
};
