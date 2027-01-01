//! The building's sound: the `WMOAreaTable` fields of the room the player is indoors in, by the
//! zone-text claim (`0x67e5c4` tests the bit `0x6704a0` reads). Indoors they are the whole answer
//! for zone music, ambience, intro and reverb (`0x67e670`): a field the building leaves at 0 is
//! silence, and the terrain area under it plays no part.

use bevy::prelude::*;

use benilla_formats::{AreaAudio, AreaSoundCatalog, WmoAreaSound};
use benilla_world::schedule::WorldStage;
use benilla_world::wmo_portal::WmoInteriorKeys;

/// The room the player is in; `None` is outdoors.
#[derive(Resource, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CurrentInterior(pub(crate) Option<InteriorAudio>);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct InteriorAudio {
    /// The room, whose change applies its sound again even where the fields match (`0x67e6ac`).
    pub(crate) keys: WmoInteriorKeys,
    pub(crate) sound: WmoAreaSound,
}

/// The audio of where the player is: the room's indoors, else the terrain area's.
pub(super) fn audio_here(
    areas: &AreaSoundCatalog,
    interior: Option<InteriorAudio>,
    area: Option<u32>,
) -> Option<AreaAudio<'_>> {
    match interior {
        Some(room) => Some(areas.indoor(&room.sound)),
        None => areas.resolve(area?),
    }
}

/// Publish the room's sound; log transitions by room name.
fn resolve_interior(
    world: benilla_world::world_point::WorldPoint,
    mut current: ResMut<CurrentInterior>,
) {
    let rows = world.area_interior_rows();
    let audio = rows.as_ref().map(|(keys, group, whole)| InteriorAudio {
        keys: *keys,
        sound: WmoAreaSound::of(group.as_ref(), whole.as_ref()),
    });
    if current.0 != audio {
        match &rows {
            Some((_, group, whole)) => {
                let name = [group, whole]
                    .into_iter()
                    .flatten()
                    .map(|r| r.name.as_str())
                    .find(|n| !n.is_empty());
                info!("interior: {}", name.unwrap_or("(unnamed)"));
            }
            None => info!("interior: outside"),
        }
        current.0 = audio;
    }
}

/// `OnExit(InWorld)`: clear the room so the glue and the next login do not inherit it.
fn leave_world(mut current: ResMut<CurrentInterior>) {
    current.0 = None;
}

/// Registration hook for [`super::SoundPlugin`].
pub(super) fn plugin(app: &mut App) {
    app.init_resource::<CurrentInterior>()
        .add_systems(
            Update,
            resolve_interior
                .run_if(super::world_audio_live)
                .in_set(WorldStage::Present)
                .after(benilla_world::wmo_portal::WmoPvsSet),
        )
        .add_systems(
            OnExit(crate::client_state::ClientState::InWorld),
            leave_world,
        );
}
