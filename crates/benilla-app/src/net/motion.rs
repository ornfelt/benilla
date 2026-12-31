//! Per-frame motion for streamed units between server packets. A [`Spline`] is a server path
//! sampled at constant speed, from `SMSG_MONSTER_MOVE` or joined mid-path from a create block;
//! [`RemoteMotion`] is another player's flag-driven dead-reckoning, snapped to each new packet,
//! with a jump played out locally under gravity. Poses live in raw WoW space on the components;
//! the `Transform` is derived from them and keeps the renderer's baked scale.

use benilla_assets::coords::{wow_rotation_to_bevy, wow_to_bevy};
use bevy::prelude::*;

mod facing;
mod modes;
mod path_start;
mod relay;
mod remote;
pub(crate) mod spline;
#[cfg(test)]
mod tests;

pub(crate) use facing::drive_display_facing;
pub(crate) use facing::DisplayFacing;
pub(crate) use facing::FacingStep;
pub(in crate::net) use facing::{resolve_facing, set_raw_facing, smoothed};
pub(crate) use modes::UnitMoveModes;
pub(in crate::net) use modes::ROOT_APPLY_WIPE;
pub(in crate::net) use path_start::{duration_ms, far_stop, from_where_it_stands};
pub(crate) use relay::{PendingMove, RelayMove};
pub(crate) use remote::extrapolate_riders;
pub(crate) use remote::jump_seed;
#[cfg(test)]
pub(in crate::net) use remote::RemoteBody;
pub(in crate::net) use remote::{
    apply_move, arrival_snap, catch_up, owner_of, trace_relay, MoverFrame, MoverWorld, RelayOutcome,
};
pub(super) use remote::{drain_pending_moves, extrapolate_remote_units};
pub(crate) use remote::{FallArc, FallHeight, MoveTick, RemoteMotion};
pub(crate) use spline::grounded_y;
pub(super) use spline::{
    create_spline, ground_clamp_creatures, mark_swimming_creatures, monster_move_spline,
    ridden_create_path, sample_splines, snap_from_three_yards, trace_create_spline,
    trace_move_snap,
};
pub(crate) use spline::{CreatureSwimming, HeldSpline, Spline, SplineStopped};

/// The Bevy rotation of a wire yaw (radians about WoW +Z): a Bevy +Y yaw with no 180° offset,
/// unlike doodad and WMO placement.
pub(super) fn wire_yaw(orientation: f32) -> Quat {
    Quat::from_rotation_y(orientation)
}

/// The Bevy rotation of a GameObject placement: its `GAMEOBJECT_ROTATION` quaternion, which the
/// reference's render matrix and collision use (`0x5f7910`); `GAMEOBJECT_FACING` (`0x5f9fb0`) is
/// never consulted for placement.
///
/// vmangos fills `rotation2/3` from the facing when the spawn row leaves them zero
/// (`GameObject::UpdateRotationFields`), so a yaw-only row still sends `rot_z(o)`, and a row with
/// a tilt may send a non-unit quat, which `wow_rotation_to_bevy` normalizes. An absent or all-zero
/// quat (a create block folds absent fields to zero) falls back to the facing, since it would
/// normalize to `NaN`.
pub(super) fn gameobject_rotation(quat: Option<[f32; 4]>, orientation: f32) -> Quat {
    match quat {
        Some(q) if q.iter().map(|c| c * c).sum::<f32>() > 0.5 => wow_rotation_to_bevy(q),
        _ => wire_yaw(orientation),
    }
}

/// A spawn [`Transform`] from a raw-WoW position and a resolved rotation ([`wire_yaw`] or
/// [`gameobject_rotation`]).
pub(super) fn pose_transform(position: [f32; 3], rotation: Quat) -> Transform {
    Transform {
        translation: wow_to_bevy(position),
        rotation,
        ..default()
    }
}

/// Writes a raw-WoW pose onto an existing entity, keeping the renderer's baked scale; an entity
/// not yet query-visible on its spawn frame is skipped, as its spawn pose already placed it.
///
/// A create's pose: it starts a unit's display facing over at its own, as the reference's create
/// and reactivate do (`0x601020`, at `0x5fbaa8` and `0x5fbd81`). A move goes through
/// [`place_unit`].
pub(super) fn write_pose(
    commands: &mut Commands,
    transforms: &mut Query<&mut Transform>,
    e: Entity,
    position: [f32; 3],
    rotation: Quat,
) {
    if let Ok(mut t) = transforms.get_mut(e) {
        t.translation = wow_to_bevy(position);
        t.rotation = rotation;
        commands.entity(e).remove::<DisplayFacing>();
    }
}

/// Puts a unit where a movement block or a relayed move has it: its position at once, its facing as
/// the raw one its display turns to ([`set_raw_facing`]).
pub(super) fn place_unit(
    commands: &mut Commands,
    transforms: &mut Query<&mut Transform>,
    e: Entity,
    position: [f32; 3],
    orientation: f32,
) {
    if let Ok(mut t) = transforms.get_mut(e) {
        t.translation = wow_to_bevy(position);
        set_raw_facing(commands, e, &t, orientation);
    }
}

/// The yaw of a unit rotation, its attitude inside the yaw.
fn yaw_of(rotation: Quat) -> f32 {
    rotation.to_euler(EulerRot::YXZ).0
}
