pub use muzak_core::models::*;

#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenuState {
    pub target: ContextMenuTarget,
    pub point: rune::PointerPress,
}
