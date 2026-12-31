//! Facing: resolving the wire's `MonsterMoveFacing`, and the unit display-facing smoother (the
//! 1.12 client's `0x600cd0` goal chain and `+0xc98` box filter) with the turn-shuffle latch.
//!
//! A unit has three facings: its mover's raw one (`CMovement+0x1c`), which its path, its packets
//! and its dead-reckoning write; the display facing (`CGUnit+0xc98`), which closes on a goal every
//! frame, the raw facing or one of two local ones never sent, squaring up on `UNIT_FIELD_TARGET`
//! and an NPC facing you while its window is open; and the body's (`+0xc94`), the display's but for
//! a strafe's offset, which the model is drawn at. [`drive_display_facing`] alone turns the last
//! two and writes the `Transform`'s rotation, for every unit but the one we steer.
//! Deviation: the reference places collision and culling by the raw facing, ours follow the
//! display facing, because a capsule and a sphere barely change under rotation.

use benilla_assets::coords::bevy_to_wow;
use benilla_protocol::{EntityKind, MonsterMoveFacing};
use bevy::prelude::*;

use super::super::{ActiveMover, GuidIndex, NetEntity, ObjectStore, SelfPlayer};
use super::{yaw_of, CreatureSwimming, RemoteMotion, Spline};

/// The turn-shuffle latch's sign band, `[0x80c5c8]` = +1e-5 and `[0x80c5c4]` = -1e-5
/// (`0x60843b`-`0x608473`), tested on the yaw the pump applied: above it latches bit `0x800`
/// (ShuffleLeft 11), below it `0x1000` (ShuffleRight 12).
const TURN_LATCH_BAND: f32 = 1.0e-5;

/// `[0x8029d0]`, in radians, tested inclusively on the unfolded goal-minus-current delta
/// (`600eb5`-`600ec0`); inside it the goal is taken verbatim and the ring resets.
const DEAD_BAND: f32 = 0.01;

/// `[0x8029b0]`: a plain mean over the 4-sample ring.
const RING_AVG: f32 = 0.25;

/// `[0x7ffa24]`: with the overshoot clamp binding, the error halves every pump.
const STEP_FRACTION: f32 = 0.5;

/// `UNIT_FLAG_STUNNED`, goal-chain row 4.
const UNIT_FLAG_STUNNED: u32 = 0x0004_0000;

/// `UNIT_FLAG_PLAYER_CONTROLLED`, goal-chain row 6 with the player type bit: vmangos sets it on
/// every player (`Player.cpp:462`) and clears it while a creature charms one
/// (`SpellAuras.cpp:3279`).
const UNIT_FLAG_PLAYER_CONTROLLED: u32 = 0x8;

/// The `EmoteFlags` bit that permits the target and interaction facing during a state emote
/// (`600d98 test ch,0x20`); the name is ours, the tested bit is the reference's.
const EMOTE_PERMITS_FACING: u32 = benilla_formats::EMOTE_FLAG_INTERACTION;

/// A unit's facings between frames, for [`drive_display_facing`]. A create starts it over at the
/// create's facing (`0x601020`, called at `0x5fbaa8` and `0x5fbd81`); nothing on a move does.
#[derive(Component, Clone, Copy)]
pub(crate) struct DisplayFacing {
    /// The raw facing of a unit with no mover state; one with it reads its mover's
    /// ([`RemoteMotion::orientation`], as `0x600ce3` reads `unit+0x9c4`).
    raw: f32,
    /// The display facing, `+0xc98`.
    shown: f32,
    /// The body's, `+0xc94`.
    body: f32,
    /// The delta ring, `+0xc9c..+0xca8`; a zero head means the next pump takes the ring-fill leg.
    hist: [f32; 4],
}

impl DisplayFacing {
    /// A unit shown at `shown` whose raw facing is `raw`, its ring empty.
    pub(in crate::net) fn turning(shown: f32, raw: f32) -> Self {
        let shown = shown.rem_euclid(std::f32::consts::TAU);
        Self {
            raw,
            shown,
            body: shown,
            hist: [0.0; 4],
        }
    }

    /// The raw facing, what the unit's own packets carry.
    pub(crate) fn raw(&self) -> f32 {
        self.raw
    }

    pub(in crate::net) fn set_raw(&mut self, raw: f32) {
        self.raw = raw;
    }

    /// Turns a rider with its deck by `turn`, the frame's; its raw facing is then `raw`. The
    /// reference keeps both facings in the deck's frame and reads them through it (`0x600cb0`,
    /// `0x607eb0`).
    pub(crate) fn carry(&mut self, turn: f32, raw: f32) {
        self.raw = raw;
        self.shown = (self.shown + turn).rem_euclid(std::f32::consts::TAU);
        self.body += turn;
    }
}

/// Sets the raw facing a unit's display turns to (`0x6198e0` into `CMovement+0x1c`), keeping the
/// display and its ring. A unit with no state yet turns from `t`, where it is drawn.
pub(in crate::net) fn set_raw_facing(commands: &mut Commands, e: Entity, t: &Transform, raw: f32) {
    commands
        .entity(e)
        .entry::<DisplayFacing>()
        .and_modify(move |mut d| d.raw = raw)
        .or_insert(DisplayFacing::turning(yaw_of(t.rotation), raw));
}

/// Whether [`drive_display_facing`] turns this body: any unit, player or creature, but the one we
/// steer, which shows its raw facing at once (`0x600d03`). The tick's own call (`0x608070`) skips
/// the unit the camera follows (`0x60805b`), whose smoother the camera runs instead (`0x50f7a1`).
pub(in crate::net) fn smoothed(kind: Option<EntityKind>, active_mover: bool) -> bool {
    !active_mover && matches!(kind, Some(EntityKind::Unit | EntityKind::Player))
}

/// The signed yaw the facing pump applied this frame (positive turns left), the client's
/// `0x607ed0` shuffle latch input; removed the frame the body stops moving.
#[derive(Component)]
pub(crate) struct FacingStep(pub(crate) f32);

/// Which goal-chain row won, for the `face` trace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GoalSource {
    Raw,
    /// Row 7, the bearing to `UNIT_FIELD_TARGET`.
    Target,
    /// Row 9, the bearing to the local player from the interaction NPC.
    Interact,
}

impl GoalSource {
    fn tag(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Target => "target",
            Self::Interact => "interact",
        }
    }
}

/// A [`MonsterMoveFacing`] as a WoW orientation for a unit at `unit_pos`: `Spot` and `Target`
/// are [`heading_between`] the two; `None` for no facing and for an unstreamed target.
pub(in crate::net) fn resolve_facing(
    facing: MonsterMoveFacing,
    unit_pos: [f32; 3],
    target_pos: impl FnOnce(u64) -> Option<[f32; 3]>,
) -> Option<f32> {
    match facing {
        MonsterMoveFacing::None => None,
        MonsterMoveFacing::Angle(a) => Some(a),
        MonsterMoveFacing::Spot(spot) => Some(heading_between(unit_pos, spot)),
        MonsterMoveFacing::Target(guid) => target_pos(guid).map(|to| heading_between(unit_pos, to)),
    }
}

/// `HeadingBetweenPoints` (`0x47f220`): the x-y heading from `from` to `to`. Under 2^-22
/// (`[0x8029d4]`) a difference takes a fixed heading: `|dx|` gives 1.5π for `dy < 0`, else 0.5π
/// (so a point under the unit is 0.5π); then `|dy|` gives π when `to` lies behind in x, else 0;
/// otherwise `atan2(dy, dx)`. `dx` is rounded to a float and `dy` is not (`0x47f22a`).
pub(super) fn heading_between(from: [f32; 3], to: [f32; 3]) -> f32 {
    use std::f32::consts::PI;
    const TINY: f32 = 1.0 / 4_194_304.0;
    let dx = to[0] - from[0];
    let dy = f64::from(to[1]) - f64::from(from[1]);
    if dx.abs() < TINY {
        return if dy < 0.0 { 1.5 * PI } else { 0.5 * PI };
    }
    if dy.abs() < f64::from(TINY) {
        return if to[0] < from[0] { PI } else { 0.0 };
    }
    dy.atan2(f64::from(dx)) as f32
}

/// The horizontal bearing from `from` to `to`, `None` when they coincide.
fn bearing(from: [f32; 3], to: [f32; 3]) -> Option<f32> {
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    (dx * dx + dy * dy >= 1.0e-4).then(|| dy.atan2(dx))
}

/// Goal-chain row 3 (`600d6c`-`600d9d`): a state emote (`UNIT_NPC_EMOTESTATE`) whose
/// `Emotes.dbc` flags lack [`EMOTE_PERMITS_FACING`] pins the unit to its raw facing; an absent
/// or unknown emote suppresses nothing.
fn emote_suppresses_facing(emote_state: u32, flags: impl FnOnce(u32) -> Option<u32>) -> bool {
    if emote_state == 0 {
        return false;
    }
    match flags(emote_state) {
        Some(f) => f & EMOTE_PERMITS_FACING == 0,
        None => false, // the client's `rec == 0` leg
    }
}

/// One pump of the client's `+0xc98` box filter (`0x600cd0`, `600ea8`-`600fd5`). It has no `dt`:
/// the reference halves the error per frame, not per second.
fn filter_step(cur: f32, goal: f32, hist: &mut [f32; 4]) -> f32 {
    use std::f32::consts::TAU;
    let raw_delta = goal - cur;
    if raw_delta.abs() <= DEAD_BAND {
        *hist = [0.0; 4];
        return goal.rem_euclid(TAU);
    }
    let delta = crate::creature_anim::wrap_pi(raw_delta);
    // A reversal empties the ring (`600f12`-`600f3b`).
    if delta * hist[0] < 0.0 {
        hist[0] = 0.0;
    }
    let step = if hist[0] == 0.0 {
        *hist = [delta; 4]; // the ring-fill leg, no averaging (`600f50`-`600f6a`)
        delta
    } else {
        hist.copy_within(0..3, 1); // `600f76 memmove(+0xca0, +0xc9c, 12)`
        hist[0] = delta;
        let avg = hist.iter().sum::<f32>() * RING_AVG;
        // Never overshoot the goal (`600f9e`-`600fc9`).
        if avg.abs() > delta.abs() {
            delta
        } else {
            avg
        }
    };
    (cur + step * STEP_FRACTION).rem_euclid(TAU)
}

/// Turns every unit's display facing toward the goal the client's `0x600cd0` chain picks, in its
/// branch order (the order is the behaviour), then its body (`0x608075`-`0x608239`):
///
/// | row | test | goal |
/// |---|---|---|
/// | 0 | the body we steer | excluded by [`ActiveMover`] |
/// | 1 | moving: the mover's flags `& 0xf` (`0x600da5`), a path's or a relay's ([`moving`]) | raw |
/// | 2 | `standState != 0` | raw |
/// | 3 | a state emote lacking [`EMOTE_PERMITS_FACING`] | raw |
/// | 4 | [`UNIT_FLAG_STUNNED`] | raw |
/// | 5 | the combat override `+0xc58 & 1` to `+0xcac` (writer `0x624f10`) | not built |
/// | 6 | [`UNIT_FLAG_PLAYER_CONTROLLED`] and the player type bit (`0x600df6`-`0x600e08`) | raw |
/// | 7 | `UNIT_FIELD_TARGET` is nonzero | bearing to that unit, or raw when it is not found |
/// | 9 | this unit is the interaction NPC | bearing to the local player |
/// | - | none of the above | raw |
///
/// No range, line-of-sight, faction or alive test is on this path; the window's own range close
/// is the only leash. The body takes the display at once, its chase's clock `+0xcb0` stamped only
/// for the unit we steer (`0x600d2b`), but for a strafe, which eases it to the side.
///
/// It runs once the movers and the decks have moved, as the reference's per-unit update follows
/// its movement tick.
#[allow(clippy::type_complexity, clippy::too_many_arguments)] // one Bevy system's full input set
pub(crate) fn drive_display_facing(
    mut commands: Commands,
    index: Res<GuidIndex>,
    // `Option<Res<_>>` throughout: a headless test mounts this system without the UI plugins.
    time: Option<Res<Time<Real>>>,
    interact: Option<Res<crate::ui_session::InteractNpc>>,
    emotes: Option<Res<crate::sound::EmoteSounds>>,
    units: Query<
        (
            Entity,
            &NetEntity,
            &ObjectStore,
            Option<&RemoteMotion>,
            Option<&Spline>,
            Has<CreatureSwimming>,
        ),
        Without<ActiveMover>,
    >,
    self_q: Query<Entity, With<SelfPlayer>>,
    mut transforms: Query<&mut Transform>,
    mut facings: Query<&mut DisplayFacing>,
    mut twists: Query<&mut crate::creature_anim::BodyTwist>,
    latched: Query<Entity, (With<FacingStep>, Without<ActiveMover>)>,
    // The body we steer keeps no state, so letting go of it starts from where it is drawn.
    steered: Query<Entity, (With<DisplayFacing>, With<ActiveMover>)>,
) {
    use crate::creature_anim::{
        ease_strafe_yaw, move_flags, strafe_body_offset, swim_body_rotation, wrap_pi,
    };
    let now = std::time::Instant::now();
    let dt = time.map_or(0.0, |t| t.delta_secs());
    let self_pos = self_q
        .iter()
        .next()
        .and_then(|e| transforms.get(e).ok())
        .map(|t| bevy_to_wow(t.translation));
    let interact_npc = interact.and_then(|r| r.0);

    // Collect goals first, then apply, so no transform is borrowed mutably while another is read.
    let mut goals: Vec<Turn> = Vec::new();
    for (e, net, store, motion, spline, swimming) in &units {
        if !smoothed(Some(net.kind), false) {
            continue; // a GameObject sits at its authored facing
        }
        let fields = &store.0;
        let flags = match (spline, motion) {
            (Some(_), _) => move_flags::FORWARD,
            (None, m) => m.map_or(0, |m| m.flags),
        };
        let mut turn = Turn {
            e,
            goal: None,
            source: GoalSource::Raw,
            raw: motion.map(|m| m.orientation),
            // Swimming and dead units take no strafe offset (`0x60807e`, `0x60808f`).
            offset: if flags & move_flags::SWIMMING != 0 || fields.unit_health() == Some(0) {
                0.0
            } else {
                strafe_body_offset(flags)
            },
            tilt: match (spline, motion) {
                (Some(s), _) => s.tilt(now, swimming),
                (None, Some(m)) => swim_body_rotation(0.0, m.flags, m.pitch),
                (None, None) => Quat::IDENTITY,
            },
            // `0x6083f9`-`0x608435`, and the turn keys, which pick the shuffle themselves
            // (`0x608499`, `0x6084a9`).
            shuffles: flags
                & (move_flags::ANY_MOVE
                    | move_flags::TURN_LEFT
                    | move_flags::TURN_RIGHT
                    | move_flags::FALLING
                    | move_flags::SWIMMING)
                == 0
                && fields.unit_stand_state() == 0,
        };
        let player_controlled = matches!(net.kind, EntityKind::Player)
            && fields.unit_flags() & UNIT_FLAG_PLAYER_CONTROLLED != 0;
        // Rows 1 to 4, and 6.
        let raw = moving(spline.is_some(), motion)
            || fields.unit_stand_state() != 0
            || fields.unit_flags() & UNIT_FLAG_STUNNED != 0
            || player_controlled
            || emote_suppresses_facing(fields.unit_emote_state(), |id| {
                emotes.as_ref().and_then(|c| c.emote_flags(id))
            });
        if !raw {
            let Ok(unit_t) = transforms.get(e) else {
                continue;
            };
            let unit_pos = bevy_to_wow(unit_t.translation);
            // Row 7: a nonzero target is looked up (`0x600e18` → `0x600e4a` → `0x468460`), and one
            // that is not found leaves the raw facing (`0x600e62` je `0x600ea5`); only a zero
            // target goes on to row 9, whose `InteractNpc` stands for the client's global
            // `[0xb4e2d0]`, the open NPC window.
            let (at, source) = match fields.unit_target() {
                Some(g) => (
                    index
                        .0
                        .get(&g)
                        .and_then(|&te| transforms.get(te).ok())
                        .map(|t| bevy_to_wow(t.translation)),
                    GoalSource::Target,
                ),
                None => (
                    self_pos.filter(|_| interact_npc == Some(e)),
                    GoalSource::Interact,
                ),
            };
            if let Some(goal) = at.and_then(|at| bearing(unit_pos, at)) {
                (turn.goal, turn.source) = (Some(goal), source);
            }
        }
        goals.push(turn);
    }

    let mut stepping: bevy::ecs::entity::EntityHashSet = default();
    for turn in goals {
        let e = turn.e;
        let Ok(mut tf) = transforms.get_mut(e) else {
            continue;
        };
        let mut held = facings.get_mut(e).ok();
        let mut state = held.as_deref().copied().unwrap_or_else(|| {
            let drawn = yaw_of(tf.rotation);
            DisplayFacing::turning(drawn, drawn)
        });
        // The raw facing is a goal, not a freeze: it swings an NPC back when its window closes,
        // and turns a unit to a relayed, placed or walked facing.
        state.raw = turn.raw.unwrap_or(state.raw);
        let goal = turn.goal.unwrap_or(state.raw);
        let (cur, was) = (state.shown, state.body);
        state.shown = filter_step(cur, goal, &mut state.hist);
        state.body = if turn.offset != 0.0 {
            ease_strafe_yaw(was, state.shown, turn.offset, dt)
        } else {
            state.shown
        };
        // Write only on change: a settled unit's facing is bitwise the goal, so a standing crowd
        // stops tripping every downstream `Changed<Transform>` gate.
        let mut rot = Quat::from_rotation_y(state.body);
        if turn.tilt != Quat::IDENTITY {
            rot *= turn.tilt;
        }
        if tf.rotation != rot {
            tf.rotation = rot;
        }
        if let Ok(mut twist) = twists.get_mut(e) {
            let gap = wrap_pi(state.shown - state.body);
            if twist.yaw_gap != gap {
                twist.yaw_gap = gap;
            }
        }
        // The latch tests the yaw this pump turned the body by (`0x607ed0`'s `param_2`, the
        // increment written to `+0xc94`), not the gap left; folded because a pump may cross the
        // wrap.
        let step = wrap_pi(state.body - was);
        if turn.shuffles && step.abs() > TURN_LATCH_BAND {
            commands.entity(e).insert(FacingStep(step));
            stepping.insert(e);
        }
        trace_face(e, turn.source, goal, cur, state.shown);
        match &mut held {
            Some(d) => **d = state,
            None => {
                commands.entity(e).insert(state);
            }
        }
    }
    for e in &latched {
        if !stepping.contains(&e) {
            commands.entity(e).remove::<FacingStep>();
        }
    }
    for e in &steered {
        commands.entity(e).remove::<DisplayFacing>();
    }
}

/// One unit's turn this frame, as [`drive_display_facing`] picks it.
struct Turn {
    e: Entity,
    /// The bearing a local goal gives; `None` for the raw facing.
    goal: Option<f32>,
    source: GoalSource,
    /// The mover's facing, when the unit has mover state.
    raw: Option<f32>,
    /// The strafing body's offset from the display.
    offset: f32,
    /// A swim's or a flight's attitude, inside the yaw.
    tilt: Quat,
    /// Whether the body's turn shuffles its feet.
    shuffles: bool,
}

/// Row 1 of [`drive_display_facing`]: the mover's flags have a direction bit (`0x600da5`, `test
/// [mover+0x40],0xf`), which a path sets at its start (`0x7c6a50` → `0x7c6ae0`) and clears at its
/// end (`0x7c6c00`).
pub(in crate::net) fn moving(splined: bool, motion: Option<&RemoteMotion>) -> bool {
    splined || motion.is_some_and(|m| m.flags & crate::creature_anim::move_flags::ANY_MOVE != 0)
}

/// The `face` trace tag: one line per turning unit per frame, naming the goal-chain row that won.
fn trace_face(e: Entity, source: GoalSource, goal: f32, cur: f32, new: f32) {
    if !benilla_assets::trace::enabled_for("face") || (new - cur).abs() < 1.0e-6 {
        return;
    }
    benilla_assets::trace::line(
        "face",
        &format!(
            "e={e} src={} goal={goal:.4} cur={cur:.4} new={new:.4} step={:.4}",
            source.tag(),
            new - cur
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use benilla_assets::coords::wow_to_bevy;
    use std::f32::consts::{FRAC_PI_2, PI, TAU};

    /// The dead-band is inclusive.
    #[test]
    fn inside_the_dead_band_the_goal_is_taken_verbatim() {
        let mut hist = [0.3; 4];
        let out = filter_step(1.0, 1.0 + DEAD_BAND, &mut hist);
        assert!((out - (1.0 + DEAD_BAND)).abs() < 1.0e-6, "snapped: {out}");
        assert_eq!(hist, [0.0; 4], "the ring resets inside the dead-band");
    }

    #[test]
    fn the_first_pump_fills_the_ring_and_halves_the_error() {
        let mut hist = [0.0; 4];
        let out = filter_step(0.0, FRAC_PI_2, &mut hist);
        assert!((out - FRAC_PI_2 / 2.0).abs() < 1.0e-5, "half way: {out}");
        assert_eq!(hist, [FRAC_PI_2; 4], "the ring fills with the delta");
    }

    #[test]
    fn the_error_halves_per_pump_and_pi_settles_in_nine() {
        let mut hist = [0.0; 4];
        let (goal, mut cur) = (PI, 0.0);
        let mut pumps = 0;
        while crate::creature_anim::wrap_pi(goal - cur).abs() > DEAD_BAND && pumps < 64 {
            let prev = crate::creature_anim::wrap_pi(goal - cur).abs();
            cur = filter_step(cur, goal, &mut hist);
            let now = crate::creature_anim::wrap_pi(goal - cur).abs();
            assert!(now < prev, "each pump closes the gap: {prev} -> {now}");
            pumps += 1;
        }
        assert!(
            (8..=9).contains(&pumps),
            "pi settles in 8-9 pumps, took {pumps}"
        );
    }

    #[test]
    fn a_reversal_resets_the_ring_head() {
        let mut hist = [0.4; 4];
        filter_step(0.0, -1.0, &mut hist);
        assert!(
            hist[0] < 0.0,
            "the head carries the new direction: {hist:?}"
        );
        assert_eq!(
            hist[1], hist[0],
            "and the ring refilled rather than averaged"
        );
    }

    #[test]
    fn the_turn_takes_the_short_arc() {
        let mut hist = [0.0; 4];
        // The goal is 0.2 rad counterclockwise of `cur`, across the wrap.
        let out = filter_step(TAU - 0.1, 0.1, &mut hist);
        let moved = crate::creature_anim::wrap_pi(out - (TAU - 0.1));
        assert!(moved > 0.0 && moved < 0.2, "short way, part way: {moved}");
    }

    #[test]
    fn the_emote_state_gate_matches_the_clients_bl() {
        assert!(!emote_suppresses_facing(0, |_| Some(0)), "no emote state");
        assert!(!emote_suppresses_facing(7, |_| None), "unknown record");
        assert!(
            emote_suppresses_facing(7, |_| Some(0)),
            "a valid record without the bit suppresses"
        );
        assert!(
            !emote_suppresses_facing(7, |_| Some(EMOTE_PERMITS_FACING)),
            "the bit permits the facing"
        );
    }

    #[test]
    fn the_interaction_npc_turns_to_face_us_and_swings_back_on_close() {
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .init_resource::<crate::ui_session::InteractNpc>()
            .add_systems(Update, drive_display_facing);
        // Us at the origin; the vendor 5 yd along +x, facing +x, away from us.
        let me = app
            .world_mut()
            .spawn((SelfPlayer, ActiveMover, Transform::default()))
            .id();
        let _ = me;
        let npc = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore::default(),
                Transform {
                    translation: wow_to_bevy([5.0, 0.0, 0.0]),
                    rotation: Quat::from_rotation_y(0.0),
                    ..default()
                },
            ))
            .id();

        let yaw = |app: &App| yaw_of(app.world().entity(npc).get::<Transform>().unwrap().rotation);
        app.update();
        assert!(
            (yaw(&app) - 0.0).abs() < 1.0e-4,
            "the seeding frame does not turn: {}",
            yaw(&app)
        );
        assert!(
            app.world().entity(npc).contains::<DisplayFacing>(),
            "the seeding frame inserts the smoother state"
        );
        for _ in 0..16 {
            app.update();
        }
        assert!(
            (yaw(&app) - 0.0).abs() < 1.0e-4,
            "no window, no turn: {}",
            yaw(&app)
        );

        // We are due west of the vendor: a bearing of pi.
        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = Some(npc);
        for _ in 0..16 {
            app.update();
        }
        let facing_us = yaw(&app);
        assert!(
            crate::creature_anim::wrap_pi(facing_us - PI).abs() <= DEAD_BAND,
            "the vendor faces us within the dead-band, got {facing_us}"
        );

        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = None;
        for _ in 0..16 {
            app.update();
        }
        let back = yaw(&app);
        assert!(
            crate::creature_anim::wrap_pi(back - 0.0).abs() <= DEAD_BAND,
            "the vendor swings back to its authored heading, got {back}"
        );
    }

    /// A nonzero target the client cannot find leaves the raw facing, even with the unit's window
    /// open: the lookup's failure goes to the raw goal (`0x600e62` je `0x600ea5`), and only a zero
    /// target reaches the interaction row.
    #[test]
    fn an_npc_whose_target_is_not_found_keeps_its_raw_facing_at_its_window() {
        use benilla_protocol::ObjectFields;
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .init_resource::<crate::ui_session::InteractNpc>()
            .add_systems(Update, drive_display_facing);
        // Us at the origin; the vendor 5 yd along +x, facing +x, away from us, its target guid
        // 99, which nothing here holds.
        app.world_mut()
            .spawn((SelfPlayer, ActiveMover, Transform::default()));
        let npc = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore(ObjectFields::from_pairs(&[(16, 99), (17, 0)])),
                Transform::from_translation(wow_to_bevy([5.0, 0.0, 0.0])),
            ))
            .id();
        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = Some(npc);
        for _ in 0..16 {
            app.update();
        }
        let yaw = yaw_of(app.world().entity(npc).get::<Transform>().unwrap().rotation);
        assert!(
            crate::creature_anim::wrap_pi(yaw).abs() <= DEAD_BAND,
            "the vendor keeps its raw facing, not ours (pi): {yaw}"
        );
    }

    /// The latch is held while under 0.05 rad of the turn remains, a gap a "close enough"
    /// threshold would release.
    #[test]
    fn the_latch_carries_the_step_applied_not_the_gap_remaining() {
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .init_resource::<crate::ui_session::InteractNpc>()
            .add_systems(Update, drive_display_facing);
        // A bearing of +2.601 rad, reached counterclockwise: every step is a left turn.
        app.world_mut().spawn((
            SelfPlayer,
            ActiveMover,
            Transform::from_translation(wow_to_bevy([0.0, 3.0, 0.0])),
        ));
        let npc = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore::default(),
                Transform {
                    translation: wow_to_bevy([5.0, 0.0, 0.0]),
                    rotation: Quat::from_rotation_y(0.0),
                    ..default()
                },
            ))
            .id();
        let yaw = |app: &App| yaw_of(app.world().entity(npc).get::<Transform>().unwrap().rotation);
        let step = |app: &App| app.world().entity(npc).get::<FacingStep>().map(|f| f.0);

        app.update(); // the seeding frame
        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = Some(npc);

        let goal = 3.0f32.atan2(-5.0);
        let (mut latched_inside_the_old_band, mut pumps) = (false, 0);
        for _ in 0..24 {
            let before = yaw(&app);
            app.update();
            let after = yaw(&app);
            let applied = crate::creature_anim::wrap_pi(after - before);
            match step(&app) {
                Some(s) => {
                    pumps += 1;
                    assert!(
                        (s - applied).abs() < 1.0e-6,
                        "the latch carries the applied step: {s} vs {applied}"
                    );
                    assert!(s > 0.0, "a counterclockwise turn latches LEFT: {s}");
                    if crate::creature_anim::wrap_pi(goal - after).abs() < 0.05 {
                        latched_inside_the_old_band = true;
                    }
                }
                None => assert!(
                    applied.abs() <= TURN_LATCH_BAND,
                    "unlatched, but the body moved {applied}"
                ),
            }
        }
        assert!(
            (9..=11).contains(&pumps),
            "this bearing closes in ten pumps, got {pumps}"
        );
        assert!(
            latched_inside_the_old_band,
            "the latch outlives the old ~3° stand-in — that gap IS the missing half of the shuffle"
        );
        assert!(
            !app.world().entity(npc).contains::<FacingStep>(),
            "and drops once the body stops moving"
        );
    }

    /// Row 7 sits above row 9: a fighting vendor keeps facing its victim.
    #[test]
    fn a_target_outranks_the_interaction_face_me() {
        use benilla_protocol::ObjectFields;
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .init_resource::<crate::ui_session::InteractNpc>()
            .add_systems(Update, drive_display_facing);
        app.world_mut()
            .spawn((SelfPlayer, ActiveMover, Transform::default()));
        // The victim is due north of the vendor: a bearing of +pi/2.
        let victim = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore::default(),
                Transform::from_translation(wow_to_bevy([5.0, 5.0, 0.0])),
            ))
            .id();
        // UNIT_FIELD_TARGET is field 16, a guid pair; the victim is guid 7.
        let npc = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore(ObjectFields::from_pairs(&[(16, 7), (17, 0)])),
                Transform::from_translation(wow_to_bevy([5.0, 0.0, 0.0])),
            ))
            .id();
        app.world_mut()
            .resource_mut::<GuidIndex>()
            .0
            .insert(7, victim);
        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = Some(npc);
        for _ in 0..24 {
            app.update();
        }
        let yaw = yaw_of(app.world().entity(npc).get::<Transform>().unwrap().rotation);
        assert!(
            crate::creature_anim::wrap_pi(yaw - FRAC_PI_2).abs() <= DEAD_BAND,
            "the vendor squares up on its victim (+pi/2), not on us (pi): {yaw}"
        );
    }

    #[test]
    fn a_settled_unit_stops_dirtying_its_transform() {
        #[derive(Resource, Default)]
        struct Dirty(usize);
        fn spy(q: Query<Entity, (Changed<Transform>, With<NetEntity>)>, mut out: ResMut<Dirty>) {
            out.0 = q.iter().count();
        }
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .init_resource::<crate::ui_session::InteractNpc>()
            .init_resource::<Dirty>()
            .add_systems(Update, (drive_display_facing, spy).chain());
        // Off the vendor's axis: a goal at exactly pi sits on the wrap, where the unfolded-delta
        // dead-band never snaps and the ease only goes quiet by underflow, ~16 pumps later.
        app.world_mut().spawn((
            SelfPlayer,
            ActiveMover,
            Transform::from_translation(wow_to_bevy([0.0, 3.0, 0.0])),
        ));
        let npc = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind: EntityKind::Unit,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore::default(),
                Transform {
                    translation: wow_to_bevy([5.0, 0.0, 0.0]),
                    rotation: Quat::from_rotation_y(0.0),
                    ..default()
                },
            ))
            .id();
        // The control: a turning vendor dirties its transform.
        app.world_mut()
            .resource_mut::<crate::ui_session::InteractNpc>()
            .0 = Some(npc);
        app.update(); // seeding frame (spawn itself also reads as Changed here)
        app.update();
        assert!(
            app.world().resource::<Dirty>().0 > 0,
            "a turning unit dirties its transform"
        );
        // The turn settles in about nine pumps.
        for _ in 0..16 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<Dirty>().0,
            0,
            "a settled unit must stop dirtying its transform"
        );
    }

    /// `0x47f220`'s fixed headings: a point under the unit faces 0.5π, never "no direction".
    /// A creature's mover state, standing.
    fn standing() -> RemoteMotion {
        RemoteMotion {
            wow_pos: [5.0, 0.0, 0.0],
            orientation: 0.0,
            flags: 0,
            pitch: 0.0,
            speed: 0.0,
            vertical_velocity: 0.0,
            jump_xy_vel: [0.0; 2],
            fall_start: None,
            arc: Default::default(),
            pending: std::collections::VecDeque::new(),
            relay: Default::default(),
            last_apply_ms: 0.0,
            last_apply_pos: [5.0, 0.0, 0.0],
            fired_at_ms: None,
            body: None,
        }
    }

    /// A creature, its mover state standing, at (5, 0) and facing `yaw`, in an app that runs the
    /// pump.
    fn creature_with_a_mover(pairs: &[(u16, u32)], yaw: f32) -> (App, Entity) {
        body_with_a_mover(EntityKind::Unit, pairs, yaw)
    }

    /// [`creature_with_a_mover`] for a body of `kind`.
    fn body_with_a_mover(kind: EntityKind, pairs: &[(u16, u32)], yaw: f32) -> (App, Entity) {
        use benilla_protocol::ObjectFields;
        let mut app = App::new();
        app.init_resource::<GuidIndex>()
            .add_systems(Update, drive_display_facing);
        app.world_mut()
            .spawn((SelfPlayer, ActiveMover, Transform::default()));
        let unit = app
            .world_mut()
            .spawn((
                NetEntity {
                    kind,
                    display_id: None,
                    scale: 1.0,
                },
                ObjectStore(ObjectFields::from_pairs(pairs)),
                Transform::from_translation(wow_to_bevy([5.0, 0.0, 0.0]))
                    .with_rotation(Quat::from_rotation_y(yaw)),
                standing(),
            ))
            .id();
        (app, unit)
    }

    /// A standing creature's mover state leaves it to the pump: row 1 reads the mover's direction
    /// bits (`0x600da5`), not whether it has a mover, so it still turns to its target (row 7).
    #[test]
    fn a_creature_with_a_mover_still_turns_to_its_target() {
        // UNIT_FIELD_TARGET is field 16, a guid pair; the victim is guid 7, due north.
        let (mut app, unit) = creature_with_a_mover(&[(16, 7), (17, 0)], 0.0);
        let victim = app
            .world_mut()
            .spawn(Transform::from_translation(wow_to_bevy([5.0, 5.0, 0.0])))
            .id();
        app.world_mut()
            .resource_mut::<GuidIndex>()
            .0
            .insert(7, victim);
        for _ in 0..24 {
            app.update();
        }
        let yaw = yaw_of(
            app.world()
                .entity(unit)
                .get::<Transform>()
                .unwrap()
                .rotation,
        );
        assert!(
            crate::creature_anim::wrap_pi(yaw - FRAC_PI_2).abs() <= DEAD_BAND,
            "the creature squares up on its target (+pi/2): {yaw}"
        );
    }

    /// Row 6 sends a player to its raw facing only with unit flag `0x8` and the player type bit
    /// (`0x600df6`-`0x600e08`): one a creature charms, the flag cleared, squares up on its target
    /// as a creature does (row 7).
    #[test]
    fn a_charmed_player_turns_to_its_target() {
        use benilla_protocol::field::FIELD_UNIT_FLAGS;
        for (flags, turns) in [(0, true), (UNIT_FLAG_PLAYER_CONTROLLED, false)] {
            // UNIT_FIELD_TARGET is field 16, a guid pair; the victim is guid 7, due north.
            let (mut app, player) = body_with_a_mover(
                EntityKind::Player,
                &[(16, 7), (17, 0), (FIELD_UNIT_FLAGS, flags)],
                0.0,
            );
            let victim = app
                .world_mut()
                .spawn(Transform::from_translation(wow_to_bevy([5.0, 5.0, 0.0])))
                .id();
            app.world_mut()
                .resource_mut::<GuidIndex>()
                .0
                .insert(7, victim);
            for _ in 0..24 {
                app.update();
            }
            let yaw = yaw_of(
                app.world()
                    .entity(player)
                    .get::<Transform>()
                    .unwrap()
                    .rotation,
            );
            let want = if turns { FRAC_PI_2 } else { 0.0 };
            assert!(
                crate::creature_anim::wrap_pi(yaw - want).abs() <= DEAD_BAND,
                "flags {flags:#x}: {want} wanted, {yaw} shown"
            );
        }
    }

    fn drawn(app: &App, e: Entity) -> f32 {
        yaw_of(app.world().entity(e).get::<Transform>().unwrap().rotation)
    }

    /// The smoother runs for every unit but the one we steer (`0x608070`), a player at its raw
    /// goal (row 6) and a moving unit (row 1) as any: a new facing is closed on by halves.
    #[test]
    fn players_and_moving_units_turn_smoothly_too() {
        use crate::creature_anim::move_flags::FORWARD;
        use benilla_protocol::field::FIELD_UNIT_FLAGS;
        for (kind, flags) in [
            (EntityKind::Player, 0),
            (EntityKind::Player, FORWARD),
            (EntityKind::Unit, FORWARD),
        ] {
            let (mut app, unit) = body_with_a_mover(
                kind,
                &[(FIELD_UNIT_FLAGS, UNIT_FLAG_PLAYER_CONTROLLED)],
                0.0,
            );
            app.update();
            let mut rm = app.world_mut().get_mut::<RemoteMotion>(unit).unwrap();
            (rm.orientation, rm.flags) = (1.0, flags);
            app.update();
            let first = drawn(&app, unit);
            assert!(
                (first - 0.5).abs() < 1.0e-5,
                "{kind:?} {flags:#x}: half way, {first}"
            );
            for _ in 0..16 {
                app.update();
            }
            let last = drawn(&app, unit);
            assert!(
                (last - 1.0).abs() < 1.0e-5,
                "{kind:?} {flags:#x}: settled, {last}"
            );
        }
    }

    /// A strafing body eases to the side of its display, which stays on the raw facing, and the
    /// spine twists back through the gap (`0x6080c2`-`0x6080f0`).
    #[test]
    fn a_strafing_body_eases_to_the_side_of_its_display() {
        use crate::creature_anim::{move_flags::STRAFE_LEFT, BodyTwist};
        let (mut app, unit) = body_with_a_mover(EntityKind::Player, &[], 1.0);
        app.init_resource::<Time<Real>>();
        app.world_mut()
            .entity_mut(unit)
            .insert(BodyTwist::new(None, None));
        let mut rm = app.world_mut().get_mut::<RemoteMotion>(unit).unwrap();
        (rm.orientation, rm.flags) = (1.0, STRAFE_LEFT);
        for _ in 0..120 {
            app.world_mut()
                .resource_mut::<Time<Real>>()
                .advance_by(std::time::Duration::from_millis(16));
            app.update();
        }
        let side = drawn(&app, unit);
        assert!(
            (side - 1.0 - FRAC_PI_2).abs() < 1.0e-2,
            "to the side: {side}"
        );
        let gap = app.world().get::<BodyTwist>(unit).unwrap().yaw_gap;
        assert!((gap + FRAC_PI_2).abs() < 1.0e-2, "twisted back: {gap}");
        // Standing, the body is on its display at once.
        app.world_mut().get_mut::<RemoteMotion>(unit).unwrap().flags = 0;
        app.update();
        assert!((drawn(&app, unit) - 1.0).abs() < 1.0e-5);
    }

    /// A deck turns its rider's display with it, so a rider at rest aboard never lags the deck
    /// (`0x600cb0` reads the facing through the transport).
    #[test]
    fn a_deck_carries_its_riders_display() {
        let mut d = DisplayFacing::turning(1.0, 1.0);
        d.carry(0.5, 1.5);
        assert_eq!(filter_step(d.shown, d.raw, &mut d.hist), 1.5);
        assert_eq!(d.body, 1.5);
    }

    /// A path's end writes a smoothed creature's raw facing, which its display turns to over the
    /// next pumps (`0x600cd0`), not at once: its mover state standing, the pump keeps its state.
    #[test]
    fn a_creatures_path_end_facing_is_turned_to_not_snapped() {
        let (mut app, unit) = creature_with_a_mover(&[], 0.0);
        app.world_mut()
            .entity_mut(unit)
            .insert(DisplayFacing::turning(0.0, FRAC_PI_2));
        app.world_mut()
            .get_mut::<RemoteMotion>(unit)
            .unwrap()
            .orientation = FRAC_PI_2;
        app.update();
        let first = yaw_of(
            app.world()
                .entity(unit)
                .get::<Transform>()
                .unwrap()
                .rotation,
        );
        assert!(
            first > 0.0 && first < FRAC_PI_2,
            "one pump turns partway toward the end's facing: {first}"
        );
        for _ in 0..24 {
            app.update();
        }
        let yaw = yaw_of(
            app.world()
                .entity(unit)
                .get::<Transform>()
                .unwrap()
                .rotation,
        );
        assert!(
            crate::creature_anim::wrap_pi(yaw - FRAC_PI_2).abs() <= DEAD_BAND,
            "and settles on it: {yaw}"
        );
    }

    /// A standing creature's display turns to its mover's facing, which a relayed or placed pose
    /// writes (`0x7c6420`) and the chain's raw goal reads (`0x600ce3`, `unit+0x9c4`), whatever it
    /// was seeded with.
    #[test]
    fn a_standing_creature_turns_to_its_movers_new_facing() {
        let (mut app, unit) = creature_with_a_mover(&[], 0.0);
        app.update(); // the seeding frame
        app.world_mut()
            .get_mut::<RemoteMotion>(unit)
            .unwrap()
            .orientation = FRAC_PI_2;
        for _ in 0..24 {
            app.update();
        }
        let yaw = yaw_of(
            app.world()
                .entity(unit)
                .get::<Transform>()
                .unwrap()
                .rotation,
        );
        assert!(
            crate::creature_anim::wrap_pi(yaw - FRAC_PI_2).abs() <= DEAD_BAND,
            "the creature turns to its mover's facing (+pi/2): {yaw}"
        );
    }

    #[test]
    fn heading_between_takes_the_references_fixed_headings() {
        let o = [10.0, 20.0, 0.0];
        assert_eq!(
            heading_between(o, [10.0, 20.0, 5.0]),
            0.5 * PI,
            "under the unit"
        );
        assert_eq!(heading_between(o, [10.0, 25.0, 0.0]), 0.5 * PI);
        assert_eq!(heading_between(o, [10.0, 15.0, 0.0]), 1.5 * PI, "dy < 0");
        assert_eq!(heading_between(o, [5.0, 20.0, 0.0]), PI, "behind in x");
        assert_eq!(heading_between(o, [15.0, 20.0, 0.0]), 0.0);
        let diag = heading_between(o, [9.0, 19.0, 0.0]);
        assert!(
            (diag + 3.0 * std::f32::consts::FRAC_PI_4).abs() < 1.0e-6,
            "atan2: {diag}"
        );
    }

    #[test]
    fn a_coincident_pair_has_no_bearing() {
        assert!(bearing([1.0, 2.0, 3.0], [1.0, 2.0, 9.0]).is_none());
        let b = bearing([0.0, 0.0, 0.0], [1.0, 1.0, 0.0]).expect("a real bearing");
        assert!((b - std::f32::consts::FRAC_PI_4).abs() < 1.0e-5, "{b}");
    }
}
