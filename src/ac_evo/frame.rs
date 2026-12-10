use super::structs::{SPageFileGraphicsEvo, SPageFilePhysicsEvo, SPageFileStaticEvo};
use super::types::AcEvoFrame;

pub(super) fn build_frame(
    physics: SPageFilePhysicsEvo,
    graphics: SPageFileGraphicsEvo,
    static_data: SPageFileStaticEvo,
) -> AcEvoFrame {
    AcEvoFrame {
        physics: physics.into(),
        graphics: graphics.into(),
        static_data: static_data.into(),
    }
}
