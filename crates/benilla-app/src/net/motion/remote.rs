//! Remote-player dead-reckoning from relayed `MSG_MOVE_*`: flag-driven locomotion between the
//! 500 ms heartbeats, and a jump played locally as a ballistic arc.

use benilla_assets::coords::{bevy_to_wow, wow_to_bevy};
use benilla_collision::assemble::Body;
use benilla_protocol::{JumpInfo, MoveSpeeds};
use bevy::prelude::*;
use bevy::time::Real;

use crate::creature_anim::move_flags;
use crate::player::{GRAVITY, TERMINAL_VELOCITY};

use super::super::{ActiveMover, UnitSpeeds};
use super::relay::{PendingMove, RelayChain, RelayMove};
use super::{yaw_of, Spline};

/// Another player's movement state, set by each relayed move and dead-reckoned from `flags` in
/// between; the WoW-space pose the `Transform` is derived from. While `FALLING` the horizontal is
/// frozen at the launch and the height is a parabola, re-seeded by each jump packet's tail.
#[derive(Component, Clone)]
pub(crate) struct RemoteMotion {
    pub(crate) wow_pos: [f32; 3],
    pub(crate) orientation: f32,
    /// The `CMovement` `moveFlags` the mover last reported.
    pub(crate) flags: u32,
    /// The reported swim pitch, radians up, `0.0` unless `SWIMMING`.
    pub(crate) pitch: f32,
    /// The horizontal speed being applied, yd/s, which picks and rate-scales the gait.
    pub(crate) speed: f32,
    /// Yd/s, +Z up, while airborne; `0` on the ground.
    pub(crate) vertical_velocity: f32,
    /// The launch's `(cos, sin) * xyspeed`, frozen for the arc; `[0; 2]` on the ground. Aboard a
    /// transport it is in the deck's frame, as the wire sends it (`0x7c63ec`).
    pub(crate) jump_xy_vel: [f32; 2],
    /// This arc's start height (`+0x7c`), which every airborne apply re-derives from the packet
    /// ([`FallHeight::airborne`]); `None` on the ground. On landing, its drop to the landing is
    /// the fall height that gates the grunt and dust puff.
    pub(crate) fall_start: Option<FallHeight>,
    /// This arc's launch and clock as the last applied move gave them; zero on the ground.
    pub(crate) arc: FallArc,
    /// Not-yet-due relayed moves by fire-time, the reference's `CMovement+0x150` queue.
    pub(crate) pending: std::collections::VecDeque<PendingMove>,
    pub(crate) relay: RelayChain,
    /// Real-time ms and position of the last applied packet, `0.0` before the first; everything
    /// since is our extrapolation.
    pub(crate) last_apply_ms: f64,
    pub(crate) last_apply_pos: [f32; 3],
    /// The fire-time of the move this frame's tick fired, where its pose stands: the frame's step
    /// runs on from it, not from the frame's start ([`drain_pending_moves`]). `None`, the
    /// whole frame.
    pub(crate) fired_at_ms: Option<f64>,
    /// The mover's reference body between moves ([`RemoteBody`]); `None` until a step builds it
    /// from the last applied move.
    pub(crate) body: Option<RemoteBody>,
}

/// What an airborne status puts on its mover's arc besides the start height (`0x7c6490`): the
/// launch speed `+0xa0`, down-positive, and the fall clock `+0x78`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FallArc {
    pub(crate) zspeed: f32,
    pub(crate) ms: u32,
}

impl FallArc {
    /// The arc of a status with the word `flags`; none on the ground.
    pub(crate) fn of(flags: u32, jump: Option<JumpInfo>, fall_time: u32) -> Self {
        if flags & move_flags::FALLING == 0 {
            return Self::default();
        }
        Self {
            zspeed: jump.map_or(0.0, |j| j.zspeed),
            ms: fall_time,
        }
    }
}

/// A relayed pose's height in both frames its packet carries: the world's, and the deck's while
/// aboard (`ON_TRANSPORT`'s tail).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FallHeight {
    pub(crate) world_z: f32,
    /// The transport's guid and the deck-local z.
    pub(crate) aboard: Option<(u64, f32)>,
}

impl FallHeight {
    fn of(ev: &RelayMove) -> Self {
        Self {
            world_z: ev.position[2],
            aboard: ev.transport.as_ref().map(|t| (t.guid, t.pos.z)),
        }
    }

    /// The start height an airborne status puts on its mover: the pose's height raised by the
    /// arc's drop over the status's fall time, `z + D(ms)` (`0x7c6490` → `0x7c5f30`, stored at
    /// `0x7c64b2`; the same at `0x61a7dc`), the launch speed and the cap the status's own. Aboard,
    /// the deck-local height rises by the same drop (`0x7c6900`).
    pub(crate) fn airborne(
        position: [f32; 3],
        transport: Option<&benilla_protocol::TransportPose>,
        jump: Option<JumpInfo>,
        fall_time: u32,
        feather: bool,
    ) -> Self {
        let drop = fall_drop(jump.map_or(0.0, |j| j.zspeed), fall_time, feather);
        Self {
            world_z: position[2] + drop,
            aboard: transport.map(|t| (t.guid, t.pos.z + drop)),
        }
    }

    /// The drop from `self` down to `landing`. Aboard one transport at both ends it is the deck
    /// frame's, where a rider's `+0x7c` lives (`0x7c6900` re-seats it from the local pose), so a
    /// moving lift adds nothing. Otherwise it is the world's: a takeoff aboard reads the deck at
    /// takeoff, where the reference's leave (`0x7c6790`) maps `+0x7c` by the deck at the leave.
    fn drop_to(self, landing: Self) -> f32 {
        match (self.aboard, landing.aboard) {
            (Some((from, start)), Some((to, end))) if from == to => start - end,
            _ => self.world_z - landing.world_z,
        }
    }
}

/// The frame a relayed mover's reference state is in: the world's, or its transport's, where the
/// reference keeps a rider's position, heading and fall start (`+0x10`, `+0x68`, `+0x7c`) and
/// steps it like any mover, the swept query mapping it out by the transport's matrix (`0x6338f0`).
/// Here the step runs in the world against the deck where it stands, as our own body's does
/// (`benilla_collision::assemble`), and [`RemoteBody`], `jump_xy_vel` and `fall_start` go back into
/// the deck's frame after it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::net) enum MoverFrame {
    World,
    Deck {
        guid: u64,
        at: Transform,
    },
    /// Aboard a transport with no deck to step on ([`PosedDeck`]): the mover is not resolved, as
    /// the tick skips one flagged 0x8000000 (`0x615b4d`).
    Held,
}

impl MoverFrame {
    fn yaw(&self) -> f32 {
        match self {
            Self::Deck { at, .. } => yaw_of(at.rotation),
            _ => 0.0,
        }
    }

    /// A horizontal vector of this frame in the world's.
    fn turn_out(&self, v: [f32; 2]) -> [f32; 2] {
        match self {
            Self::Deck { .. } => turned(v, self.yaw()),
            _ => v,
        }
    }

    /// A world horizontal vector in this frame.
    fn turn_in(&self, v: [f32; 2]) -> [f32; 2] {
        match self {
            Self::Deck { .. } => turned(v, -self.yaw()),
            _ => v,
        }
    }

    /// `body`, kept in this frame, in the world's; its position is the step's to set.
    fn body_out(&self, mut body: Body) -> Body {
        if let Self::Deck { at, .. } = self {
            let z = at.translation.y;
            body.st.f7c += z;
            body.floor += z;
            turn_body(&mut body, |v| self.turn_out(v));
        }
        body
    }

    /// [`Self::body_out`]'s inverse, the position with it.
    fn body_in(&self, mut body: Body) -> Body {
        if let Self::Deck { at, .. } = self {
            let z = at.translation.y;
            body.st.pos = crate::transport::off_the_world(at, wow_to_bevy(body.st.pos));
            body.st.f7c -= z;
            body.floor -= z;
            turn_body(&mut body, |v| self.turn_in(v));
        }
        body
    }

    /// The world pose a queued move of this mover's own frame names, the pre-fire reconcile's
    /// target; `None` for one of another frame, which arms none (`0x619054`, `0x6190c5`).
    fn target(&self, mv: &RelayMove) -> Option<([f32; 3], f32)> {
        match (self, &mv.transport) {
            (Self::World, None) => Some((mv.position, mv.orientation)),
            (Self::Deck { guid, at }, Some(t)) if t.guid == *guid => {
                let (pos, yaw) =
                    crate::transport::on_deck(at, [t.pos.x, t.pos.y, t.pos.z], t.orientation);
                Some((bevy_to_wow(pos), yaw))
            }
            _ => None,
        }
    }
}

/// `v` turned `yaw` about up, WoW axes.
fn turned([x, y]: [f32; 2], yaw: f32) -> [f32; 2] {
    let (s, c) = yaw.sin_cos();
    [x * c - y * s, x * s + y * c]
}

/// Turns every horizontal direction `body` keeps between steps.
fn turn_body(body: &mut Body, turn: impl Fn([f32; 2]) -> [f32; 2]) {
    [body.st.f68, body.st.f6c] = turn([body.st.f68, body.st.f6c]);
    for v in [&mut body.st.support, &mut body.support_pt] {
        [v[0], v[1]] = turn([v[0], v[1]]);
    }
}

/// What `unit_move` did with an inbound relayed move: the `out=` field of the `rly` trace, which
/// logs discarded arrivals too.
#[derive(Clone, Copy)]
pub(in crate::net) enum RelayOutcome {
    /// Due, with an empty queue.
    Now,
    /// A path is live: applied at once (`0x618c43`).
    Forced,
    Queued,
    /// The first packet on a chain no create seeded, placed at once (only under
    /// `WOW_REMOTE_SNAP=1`: that packet's fire-time is its arrival, past the movement clock).
    Seed,
    /// A server-authored pose for our own mover, handed to the controller as a
    /// [`crate::net::SelfMoveMessage`] at arrival. Deviation: the reference paces a self move
    /// through the same replay chain as a remote's; benilla hands it over at arrival because pacing
    /// it would only delay a correction to our own pose.
    SelfMover,
    /// No entity for this guid: the packet changes nothing.
    Unknown,
}

impl RelayOutcome {
    fn tag(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Forced => "forced",
            Self::Queued => "queued",
            Self::Seed => "seed",
            Self::SelfMover => "self",
            Self::Unknown => "UNKNOWN-GUID",
        }
    }
}

/// The `rly` trace line per inbound relayed move: stamp, flags, outcome, schedule lead and queue
/// depth.
pub(in crate::net) fn trace_relay(
    guid: u64,
    mv: &RelayMove,
    chain: &RelayChain,
    now_ms: f64,
    queued: usize,
    out: RelayOutcome,
) {
    if !benilla_assets::trace::enabled() {
        return;
    }
    let lead = chain.lead_ms(now_ms);
    let kind = match mv.verb {
        benilla_protocol::RelayVerb::Heartbeat => "hb",
        benilla_protocol::RelayVerb::Teleport => "tp",
        benilla_protocol::RelayVerb::Root(_) => "rt",
        benilla_protocol::RelayVerb::Pose => "tr",
        benilla_protocol::RelayVerb::StopSwim => "ss",
        benilla_protocol::RelayVerb::Speed => "sp",
        benilla_protocol::RelayVerb::Hover => "hv",
        benilla_protocol::RelayVerb::WaterWalk => "ww",
    };
    benilla_assets::trace::line(
        "rly",
        &format!(
            "guid={guid:#x} {kind} wire={} flags={:#x} pitch={:+.3} out={} lead={lead:7.1} q={queued}",
            mv.wire_ms,
            mv.flags,
            mv.pitch,
            out.tag()
        ),
    );
}

/// Ms of dead-reckoning with nothing queued before the runaway watch reports; a moving unit
/// sends a heartbeat at least every 500 ms.
const RUNAWAY_SILENCE_MS: f64 = 2000.0;

/// The runaway watch (tag `run`): one line per silent second for a mover still moving on our
/// extrapolation alone, with its drift from the last applied position. Reporting only.
fn trace_runaway(guid_hint: Entity, rm: &RemoteMotion, now_ms: f64, silent_s: u32) {
    let d = [
        rm.wow_pos[0] - rm.last_apply_pos[0],
        rm.wow_pos[1] - rm.last_apply_pos[1],
    ];
    // Packets still landing means the server stopped relaying this unit; none means the socket.
    let (pkts, age) = crate::net::io::inbound_census();
    let age = age.map_or_else(|| "never".to_string(), |ms| format!("{ms}ms"));
    benilla_assets::trace::line(
        "run",
        &format!(
            "{guid_hint} RUNAWAY flags={:#x} silent={silent_s}s drift={:.1}yd since={:.0}ms pos=[{:.1},{:.1}] netpkts={pkts} lastpkt={age}",
            rm.flags,
            d[0].hypot(d[1]),
            now_ms - rm.last_apply_ms,
            rm.wow_pos[0],
            rm.wow_pos[1],
        ),
    );
}

/// The `rem` trace's sampling period, ms.
const REMOTE_TRACE_MS: f64 = 500.0;

/// The body tilt the swim-pitch render law presents for this mover, traced beside the reported
/// pitch.
fn rendered_pitch(rm: &RemoteMotion) -> f32 {
    let (_, x, _) = crate::creature_anim::swim_body_rotation(0.0, rm.flags, rm.pitch)
        .to_euler(bevy::math::EulerRot::YXZ);
    x
}

/// The remote-pose watch (tag `rem`), one line per mover per [`REMOTE_TRACE_MS`]:
///
/// - `dz`: this frame's height change, excluding a packet applied this frame.
/// - `held`: the horizontal travel the world took away this frame.
/// - `drop`: how far below its last packet's Z the mover is drawn.
/// - `pitch` / `tilt`: the reported swim pitch and the tilt rendered for it.
/// - `age`: ms since a packet last applied.
fn trace_remote(e: Entity, guid: u64, rm: &RemoteMotion, held: f32, dz: f32, now_ms: f64) {
    benilla_assets::trace::line(
        "rem",
        &format!(
            "{e} guid={guid:#x} flags={:#x} pos=[{:.2},{:.2},{:.2}] pitch={:+.3} tilt={:+.3} dz={dz:+.3} \
             drop={:+.3} held={held:.3} age={:.0}ms",
            rm.flags,
            rm.wow_pos[0],
            rm.wow_pos[1],
            rm.wow_pos[2],
            rm.pitch,
            rendered_pitch(rm),
            rm.last_apply_pos[2] - rm.wow_pos[2],
            now_ms - rm.last_apply_ms,
        ),
    );
}

/// `WOW_REMOTE_SNAP=1`: apply every relayed move at arrival as a raw snap, with no queue and no
/// reconcile lerp, for an A/B.
pub(in crate::net) fn arrival_snap() -> bool {
    static SNAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SNAP.get_or_init(|| std::env::var_os("WOW_REMOTE_SNAP").is_some())
}

/// `WOW_REMOTE_FLAT=1`: dead-reckon without the world (height frozen at the last packet's Z, the
/// step unswept), for an A/B.
fn flat_extrapolation() -> bool {
    static FLAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAT.get_or_init(|| std::env::var_os("WOW_REMOTE_FLAT").is_some())
}

/// `WOW_REMOTE_IDLE_GATE=off`: resolve flag-still movers against the world too, which sinks one
/// standing over a missing floor collider by 1/36 yd a frame; an A/B lever.
fn idle_gate_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| {
        std::env::var("WOW_REMOTE_IDLE_GATE").is_ok_and(|v| matches!(v.as_str(), "off" | "0"))
    })
}

/// `0x80c744`, square yards (0.0278 yd squared), compared in 2D; Z joins only while swimming
/// (`0x619090`).
const RECONCILE_TOL_SQ: f32 = 7.716e-4;

/// One frame of the pre-fire reconcile (`0x619090` arm, `0x6191c0` lerp): when the pose predicted
/// at the fire-time misses `target`, blend linearly in time so `pos` lands on it at the fire-time.
pub(super) fn reconcile_lerp(
    mut pos: [f32; 3],
    predicted: [f32; 3],
    target: [f32; 3],
    swimming: bool,
    dt: f32,
    remaining_s: f32,
) -> [f32; 3] {
    let d = [
        predicted[0] - target[0],
        predicted[1] - target[1],
        predicted[2] - target[2],
    ];
    let dist_sq = d[0] * d[0] + d[1] * d[1] + if swimming { d[2] * d[2] } else { 0.0 };
    if dist_sq < RECONCILE_TOL_SQ {
        return pos;
    }
    let f = dt / (dt + remaining_s);
    for (p, t) in pos.iter_mut().zip(target) {
        *p += (t - *p) * f;
    }
    pos
}

/// `0x8026bc`, the guard on the `0x618f80` angular velocity.
const FACING_DEAD_ZONE: f32 = 9.5367e-7;

/// One frame of the pre-fire facing interp, a remote's only smoothed facing (`0x618f80`
/// shortest-arc rate into `+0x144`, integrated by `0x7c4f30`): linear in time, landing at the
/// fire-time, where the apply snaps and `0x617e90` zeroes `+0x148`.
pub(super) fn facing_lerp(orientation: f32, target: f32, dt: f32, remaining_s: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let mut d = (target - orientation) % TAU;
    if d > PI {
        d -= TAU;
    } else if d < -PI {
        d += TAU;
    }
    if d.abs() < FACING_DEAD_ZONE {
        return orientation;
    }
    orientation + d * (dt / (dt + remaining_s))
}

/// Applies one relayed move, the reference's snap and re-seed at arrival (`0x7c6420`) or at fire
/// (`0x617e90` to `0x7c69a0`): the pose outright, the jump tail, the landing edge, the rider tail.
pub(in crate::net) fn apply_move(
    e: Entity,
    ev: &RelayMove,
    rm: &mut RemoteMotion,
    speeds: MoveSpeeds,
    now_ms: f64,
    commands: &mut Commands,
    landings: &mut MessageWriter<crate::creature_anim::HardLanding>,
) {
    use crate::creature_anim::move_flags::FALLING;
    // A transport-local pose, re-anchored each frame by `compose_riders`; no tail means off.
    let rider = ev
        .transport
        .as_ref()
        .map(|t| crate::transport::TransportRider {
            transport_guid: t.guid,
            local_pos: [t.pos.x, t.pos.y, t.pos.z],
            local_orientation: t.orientation,
        });
    match &rider {
        Some(rider) => {
            commands.entity(e).insert(rider.clone());
        }
        None => {
            commands
                .entity(e)
                .remove::<crate::transport::TransportRider>();
        }
    }
    let (vertical_velocity, jump_xy_vel) =
        jump_seed(ev.jump, ev.fall_time, ev.flags & move_flags::SAFE_FALL != 0);
    let now_falling = ev.flags & FALLING != 0;
    // The `FALLING` to grounded edge is a landing; its fall height gates the grunt and dust puff.
    let was_falling = rm.flags & FALLING != 0;
    let packet = if now_falling {
        FallHeight::airborne(
            ev.position,
            ev.transport.as_ref(),
            ev.jump,
            ev.fall_time,
            ev.flags & move_flags::SAFE_FALL != 0,
        )
    } else {
        FallHeight::of(ev)
    };
    let (new_start, drop) = fall_arc_step(was_falling, now_falling, rm.fall_start, packet);
    rm.fall_start = new_start;
    if let Some(drop) = drop {
        landings.write(crate::creature_anim::HardLanding::new(
            e,
            drop,
            rm.arc.zspeed,
        ));
    }
    rm.wow_pos = ev.position;
    rm.orientation = ev.orientation;
    // A merge through `0x75a07dff` (`0x618de7`): client-owned bits such as `ON_TRANSPORT` survive
    // a relayed word.
    rm.flags = move_flags::merge_server_authored(rm.flags, ev.flags);
    // The root verb outranks the word, after the merge: `SetRoot` (`0x7c7340`) sets `0x1000` and
    // wipes the motion bits (`& 0xffe07f00`); `ClearRoot` (`0x7c7370`) only clears the bit.
    match ev.verb {
        benilla_protocol::RelayVerb::Root(true) => {
            rm.flags = (rm.flags | move_flags::ROOT) & super::modes::ROOT_APPLY_WIPE;
        }
        benilla_protocol::RelayVerb::Root(false) => rm.flags &= !move_flags::ROOT,
        _ => {}
    }
    rm.pitch = ev.pitch;
    rm.vertical_velocity = vertical_velocity;
    rm.jump_xy_vel = jump_xy_vel;
    rm.arc = FallArc::of(ev.flags, ev.jump, ev.fall_time);
    rm.last_apply_ms = now_ms;
    rm.last_apply_pos = ev.position;
    // The move re-seeds the mover's reference body ([`reckon`] rebuilds it from the move).
    rm.body = None;
    match ev.verb {
        benilla_protocol::RelayVerb::Hover => {
            let launch = rm.flags & move_flags::HOVER != 0;
            rm.start_fall(launch, speeds, rm.flags, rider.as_ref());
        }
        benilla_protocol::RelayVerb::WaterWalk if rm.flags & move_flags::WATER_WALKING == 0 => {
            rm.start_fall(false, speeds, rm.flags, rider.as_ref());
        }
        _ => {}
    }
}

/// The movement clock a relayed move is due by at its arrival: the time the movement tick last
/// stamped (`[mgr+0x128]`, written at `0x616846` after the tick's drain), which a frame's packets
/// read as the frame before left it, the tick running after them (`0x420d63` after `0x420d55`).
/// `None` before the first tick, when no arrival is due.
#[derive(Resource, Default)]
pub(crate) struct MoveTick(pub(crate) Option<f64>);

/// Fires every due queued move (the drain `0x615c30`), then stamps the movement clock
/// ([`MoveTick`]); runs before [`extrapolate_remote_units`]. A fired move stands its mover at its
/// fire-time, which the frame's step then runs on from: `CMovement::AdvanceTo` (`0x616620`) cuts
/// each step at the queued head's time (`0x61668f`-`0x61669c`) and applies the move there
/// (`0x615c30`), so only the window's rest moves the mover under the new flags. Real time: the
/// reference's clock is the OS wall clock (`0x42c010`), and Bevy's virtual clock clamps each
/// delta to 250 ms, so a throttled window would fall behind the schedule.
#[allow(clippy::type_complexity)]
pub(in crate::net) fn drain_pending_moves(
    time: Res<Time<Real>>,
    mut commands: Commands,
    mut landings: MessageWriter<crate::creature_anim::HardLanding>,
    mut tick: ResMut<MoveTick>,
    mut q: Query<
        (Entity, &mut RemoteMotion, Option<&UnitSpeeds>),
        (Without<Spline>, Without<ActiveMover>),
    >,
) {
    let now_ms = time.elapsed_secs_f64() * 1000.0;
    for (e, mut rm, speeds) in &mut q {
        let speeds = speeds.map_or_else(MoveSpeeds::default, |s| s.0);
        while rm.pending.front().is_some_and(|ev| ev.fire_ms <= now_ms) {
            let ev = rm.pending.pop_front().expect("front checked");
            apply_move(
                e,
                &ev.mv,
                &mut rm,
                speeds,
                now_ms,
                &mut commands,
                &mut landings,
            );
            rm.fired_at_ms = Some(ev.fire_ms);
        }
    }
    tick.0 = Some(now_ms);
}

/// A remote mover's reference body (`CMovement`'s collision fields), kept between frames for what
/// the wire does not carry: the steep-support bit and its anchor `+0x80`, and a fall the body
/// started or ended on its own. Each applied move drops it ([`apply_move`]), and the next step
/// rebuilds it from the move ([`reckon`]). Aboard a transport it is in the deck's frame
/// ([`MoverFrame`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RemoteBody {
    pub(crate) body: benilla_collision::assemble::Body,
    /// The fraction of a millisecond the last step left unresolved: the layer runs in whole ms.
    pub(crate) carry_ms: f32,
}

/// What a remote mover's step meets in the world: the world's facets the reference layer resolves
/// over (`0x6721b0`), each mover's own collision size (`+0xb0`, `+0xb4`, `+0xb8`), and the liquid a
/// water-walker stands on, which is queried, not swept.
#[derive(bevy::ecs::system::SystemParam)]
pub(in crate::net) struct MoverWorld<'w, 's> {
    world: benilla_world::collision::WorldCollision<'w, 's>,
    liquid: benilla_world::world_point::UnitLiquid<'w, 's>,
    bodies: Query<
        'w,
        's,
        (
            Option<&'static crate::entities::CollisionBody>,
            Option<&'static crate::entities::CollisionHeight>,
        ),
    >,
    decks: Query<'w, 's, (), PosedDeck>,
}

/// A transport whose model is in: a mover boarding one still loading is flagged 0x8000000 until
/// its entity is ready (`0x5f55a7`, `0x5f5ffb`), and the tick skips it.
type PosedDeck = (
    With<crate::transport::Transport>,
    With<avian3d::prelude::Collider>,
);

impl MoverWorld<'_, '_> {
    /// Whether `deck` steps the movers aboard it.
    pub(in crate::net) fn steps_riders(&self, deck: Entity) -> bool {
        self.decks.contains(deck)
    }
}

/// One dead-reckoned step of a remote mover ([`reckon`]).
pub(in crate::net) struct Reckoned {
    pub(in crate::net) pos: [f32; 3],
    pub(in crate::net) orientation: f32,
    pub(in crate::net) vertical_velocity: f32,
    pub(in crate::net) speed: f32,
    /// The horizontal travel the world took away.
    pub(in crate::net) held: f32,
    /// The reference body after the step, for the caller to keep ([`RemoteBody`]); `None` when
    /// the step was not resolved.
    pub(in crate::net) body: Option<RemoteBody>,
    /// The frame `body` is in.
    pub(in crate::net) frame: MoverFrame,
}

/// `rm`'s step over `dt` from where it stands: its flags' advance ([`RemoteMotion::advance`]) gives
/// the facing and the gait, and the world has its say through the mover's reference body
/// ([`RemoteBody`]), as the reference steps every listed mover (`0x615b10` → `0x616620`): the
/// substep loop `0x616de0` hands `0x634040` the displacement `0x7c5360` gives (`0x616cb0` zeroes
/// its vertical), grounded the direction bits' velocity, falling the locked heading at `+0x84`, and
/// the fall's own arc lands it where the world stops it. The tick and the late start's catch-up
/// step alike. A flag-still mover is not resolved: `CMovement::Update`'s substep loop (`0x616e20`)
/// and the per-mover tick (`0x6166f5`) both bail on `0x20ff`, which also keeps a standing mover
/// from sinking where a WMO floor collider has not attached yet. A swimmer keeps the vertical of its
/// pitched heading (`0x616cfa`) and goes to the free-move resolver (`0x6341b6` → `0x634640`), which
/// slides it along walls and the bed; it rises no higher than the water's rest line. A rider steps
/// alike, from its world pose on the deck as it stands (`frame`); with no `world`, nothing is
/// resolved.
/// `modes` is the whole flags word, granted modes included; `owner` what its unit says of it.
#[allow(clippy::too_many_arguments)] // the step's whole input
pub(in crate::net) fn reckon(
    e: Entity,
    rm: &RemoteMotion,
    speeds: MoveSpeeds,
    modes: u32,
    owner: crate::player::MoverOwner,
    frame: MoverFrame,
    dt: std::time::Duration,
    world: Option<&MoverWorld>,
) -> Reckoned {
    let dt_s = dt.as_secs_f32();
    let (mut pos, orientation, mut vertical_velocity, speed) = rm.advance_in(&frame, speeds, dt_s);
    let mut held = 0.0f32;
    let afloat = rm.flags & move_flags::SWIMMING != 0;
    let integrating = rm.flags & move_flags::INTEGRATED != 0 || idle_gate_disabled();
    let resolver =
        world.filter(|_| integrating && frame != MoverFrame::Held && !flat_extrapolation());
    let mut kept = None;
    if let Some(MoverWorld {
        world,
        liquid,
        bodies,
        ..
    }) = resolver
    {
        let (size, height) = bodies.get(e).unwrap_or((None, None));
        let size = size.copied().unwrap_or_default();
        let (mut body, carry) = rm.body.map_or_else(
            || (body_from_move(rm, &frame), 0.0),
            |b| (frame.body_out(b.body), b.carry_ms),
        );
        body.st.pos = rm.wow_pos;
        body.st.radius = size.radius;
        body.height = height.copied().unwrap_or_default().0;
        // `0x617430`: `+0xb8` while a player drives the unit, else 2.0; `0x5fa550` also picks the
        // walkable limit, cos 50° or cos 80°.
        body.step_height = if owner.driven {
            size.step
        } else {
            crate::player::CREATURE_STEP_UP_HEIGHT
        };
        body.player_driven = owner.driven;
        body.hover_rise = crate::player::HOVER_CLIMB_RATE;
        body.st.vmax_land = TERMINAL_VELOCITY;
        body.st.vmax_swim = crate::player::FEATHER_TERMINAL_VELOCITY;
        // The wire's motion bits with the body's own fall, steep-support and falling-far state,
        // which the body keeps between moves; the granted hover raises it a yard (`0x636e81`).
        const OWN: u32 = move_flags::FALLING | 0x0400_0000 | 0x4000;
        body.st.flags =
            (rm.flags & !OWN & !0x4000_0000) | (body.st.flags & OWN) | (modes & move_flags::HOVER);
        body.walk = rm.walk_velocity(speeds, orientation);
        // `0x7c5360`'s displacement: falling, the locked heading at the locked speed; grounded,
        // the direction bits' velocity, which is the current speed and heading too.
        // The layer runs in whole ms; the displacement covers exactly those, the fraction carried.
        let total = dt_s * 1000.0 + carry;
        let ms = total.floor().max(0.0);
        let carry_out = total - ms;
        let secs = ms * 0.001;
        let disp = if body.st.flags & move_flags::FALLING != 0 {
            let v = body.st.f84 * secs;
            [body.st.f68 * v, body.st.f6c * v, 0.0]
        } else if afloat {
            let stroke = rm.swim_velocity(speeds, orientation);
            body.st.f84 = speed;
            let mut rise = stroke[2] * secs;
            // The waterline is a ceiling to the feet (`0x632c6f`), as for our own swimmer; GM
            // flight has none (`0x6030d2`).
            if rise > 0.0 && modes & move_flags::LEVITATING == 0 {
                if let Some(hit) = liquid.liquid_at(e, rm.wow_pos) {
                    let rest = hit.surface_z - crate::player::swim_enter_depth(body.height);
                    rise = rise.min((rest - rm.wow_pos[2]).max(0.0));
                }
            }
            [stroke[0] * secs, stroke[1] * secs, rise]
        } else {
            let [x, y] = body.walk;
            let speed = x.hypot(y);
            body.st.f84 = speed;
            if speed > 0.0 {
                body.st.f68 = x / speed;
                body.st.f6c = y / speed;
            }
            [x * secs, y * secs, 0.0]
        };
        let intended = [rm.wow_pos[0] + disp[0], rm.wow_pos[1] + disp[1]];
        // `WATER_WALKING` makes the liquid plane floor unless swimming or pitched at or below −37°
        // (`0x631610`-`0x63162e`).
        let water_walk = modes & move_flags::WATER_WALKING != 0
            && modes & move_flags::SWIMMING == 0
            && rm.pitch > crate::player::WATER_WALK_PITCH_FLOOR;
        let water = water_walk
            .then(|| liquid.liquid_at(e, rm.wow_pos).map(|hit| hit.surface_z))
            .flatten();
        let mask = crate::player::mover::class_word(owner.driven, water.is_some(), owner.ghost);
        // A pass whose world query fails, over a world not loaded, skips the time left
        // (`0x634154` → `0x615ae0`, `0x6342a3`): the mover stands where it got to.
        crate::player::mover::resolve_body(&mut body, world, disp, ms as i32, mask, water);
        let resolved = body.st.pos;
        held = (intended[0] - resolved[0]).hypot(intended[1] - resolved[1]);
        pos = resolved;
        vertical_velocity = if body.st.flags & move_flags::FALLING != 0 {
            -crate::player::mover::reference_fall_speed(&body.st)
        } else {
            0.0
        };
        kept = Some(RemoteBody {
            body: frame.body_in(body),
            carry_ms: carry_out,
        });
    }
    Reckoned {
        pos,
        orientation,
        vertical_velocity,
        speed,
        held,
        body: kept,
        frame,
    }
}

/// A remote mover's reference body as its last applied move leaves it: the pose and flags, a
/// fall's launch speed, clock and start height as `0x7c6490` stores them, by which the body
/// latches falling far (`0x633240`), and its frozen horizontal, all in the world's frame.
fn body_from_move(rm: &RemoteMotion, frame: &MoverFrame) -> Body {
    let mut body = Body::default();
    body.st.pos = rm.wow_pos;
    body.floor = rm.wow_pos[2];
    body.support_pt = [0.0, 0.0, 1.0];
    if rm.flags & move_flags::FALLING != 0 {
        // The wire's falling-far bit rides with the fall (`0x4000`, set by `0x633240`).
        body.st.flags = rm.flags & (move_flags::FALLING | 0x4000);
        body.st.fa0 = rm.arc.zspeed;
        body.st.f78 = rm.arc.ms as i32;
        body.st.f7c = rm
            .fall_start
            .map_or(rm.wow_pos[2], |f| match (frame, f.aboard) {
                (MoverFrame::Deck { guid, at }, Some((from, z))) if from == *guid => {
                    z + at.translation.y
                }
                _ => f.world_z,
            });
        let [x, y] = frame.turn_out(rm.jump_xy_vel);
        let speed = x.hypot(y);
        body.st.f84 = speed;
        if speed > 0.0 {
            body.st.f68 = x / speed;
            body.st.f6c = y / speed;
        }
    }
    body
}

/// What a relayed mover's unit says of it ([`crate::player::mover_owner`]), off its descriptor and
/// `find`, the units in view by guid; with no descriptor yet, a player's.
pub(in crate::net) fn owner_of<'a>(
    store: Option<&'a crate::net::ObjectStore>,
    find: impl Fn(u64) -> Option<&'a crate::net::ObjectStore>,
) -> crate::player::MoverOwner {
    store.map_or(
        crate::player::MoverOwner {
            driven: true,
            ghost: false,
        },
        |s| crate::player::mover_owner(&s.0, |guid| find(guid).map(|u| &u.0)),
    )
}

/// The late start's catch-up (`0x618bb0`, called at `0x618e5d` with the fire-time and the movement
/// clock less it): a move due at its arrival steps its mover on by the ms the clock is past the
/// fire-time, so the mover stands where it would have, had the move applied on time; the tick
/// then steps it on from there. Only a direction bit adds the lateness to the step's elapsed time
/// (`0x618bdb` → `0x618be0`), so a mover falling without one steps 0 ms (`0x7c5360` returns at
/// once for 0). The lateness is at most 500 ms: a due fire-time is at or before the clock, and
/// its skew at least −500 (`@0x618d49`). Returns whether it stepped.
pub(in crate::net) fn catch_up(
    e: Entity,
    rm: &mut RemoteMotion,
    late_ms: f64,
    speeds: MoveSpeeds,
    modes: u32,
    owner: crate::player::MoverOwner,
    frame: MoverFrame,
    world: Option<&MoverWorld>,
    landings: &mut MessageWriter<crate::creature_anim::HardLanding>,
) -> bool {
    if late_ms <= 0.0 || rm.flags & move_flags::ANY_MOVE == 0 || frame == MoverFrame::Held {
        return false;
    }
    let late = std::time::Duration::from_secs_f64(late_ms / 1000.0);
    let step = reckon(e, rm, speeds, modes, owner, frame, late, world);
    if let Some((drop, zspeed)) = rm.keep_step(&step) {
        landings.write(crate::creature_anim::HardLanding::new(e, drop, zspeed));
    }
    rm.wow_pos = step.pos;
    rm.orientation = step.orientation;
    rm.vertical_velocity = step.vertical_velocity;
    rm.speed = step.speed;
    true
}

/// Dead-reckons every remote mover in the world's frame each frame from its flags, then resolves
/// the step against the world ([`reckon`]). The wire has no blocked bit: a mover held by a wall is
/// held by ours. Real time, the clock the fire-times are on.
pub(in crate::net) fn extrapolate_remote_units(
    movers: RemoteMovers<Without<crate::transport::TransportRider>>,
) {
    step_movers(movers);
}

/// [`extrapolate_remote_units`] for the movers aboard a transport, once the decks stand where this
/// frame puts them: the reference's tick moves the transports first (`0x616820` → `0x630970`), then
/// steps the listed movers (`0x61683b` → `0x615b10`), a rider among them, boarding taking it off
/// no list but its last transport's (link `+0x8`, `0x5f5508`; the mover list's is `+0x0`).
pub(crate) fn extrapolate_riders(movers: RemoteMovers<With<crate::transport::TransportRider>>) {
    step_movers(movers);
}

/// The remote movers of one frame, by `F`, and what their step reads and writes.
#[derive(bevy::ecs::system::SystemParam)]
#[allow(clippy::type_complexity)] // one system's full input set
pub(crate) struct RemoteMovers<'w, 's, F: bevy::ecs::query::QueryFilter + 'static> {
    time: Res<'w, Time<Real>>,
    commands: Commands<'w, 's>,
    world: MoverWorld<'w, 's>,
    /// The units a charmed mover's `0x5fa550` follows its charm chain through.
    units: Query<'w, 's, &'static crate::net::ObjectStore>,
    index: Option<Res<'w, crate::net::GuidIndex>>,
    /// The decks a rider steps on.
    decks: Query<'w, 's, &'static Transform, PosedDeck>,
    landings: MessageWriter<'w, crate::creature_anim::HardLanding>,
    /// The runaway watch's last reported silent second per mover.
    warned: Local<'s, bevy::platform::collections::HashMap<Entity, u32>>,
    /// When each mover last wrote a `rem` line.
    sampled: Local<'s, bevy::platform::collections::HashMap<Entity, f64>>,
    movers: Query<
        'w,
        's,
        (
            Entity,
            &'static mut Transform,
            &'static mut RemoteMotion,
            Option<&'static UnitSpeeds>,
            Option<&'static mut crate::creature_anim::BodyTwist>,
            Has<super::FacingStep>,
            Option<&'static mut crate::transport::TransportRider>,
            // The body we steer is no rider of `compose_riders`: its deck is not this step's.
            Has<crate::net::Embodied>,
            // Trace-only: joins a `rem` line to its `rly` lines.
            Option<&'static crate::net::Guid>,
            // Modes from `SMSG_SPLINE_MOVE_*`, which vmangos sends only for a unit it drives; a
            // player's ride the pose, so the union is the reference's one `CMovement+0x40` word.
            Option<&'static crate::net::UnitMoveModes>,
            // Whose standing facing the display smoother turns ([`super::facing::smoothed`]).
            Option<&'static crate::net::NetEntity>,
            Option<&'static crate::net::ObjectStore>,
        ),
        (
            Without<Spline>,
            Without<ActiveMover>,
            Without<crate::transport::Transport>,
            F,
        ),
    >,
}

fn step_movers<F: bevy::ecs::query::QueryFilter + 'static>(movers: RemoteMovers<F>) {
    let RemoteMovers {
        time,
        mut commands,
        world,
        units,
        index,
        decks,
        mut landings,
        mut warned,
        mut sampled,
        movers: mut q,
    } = movers;
    use crate::creature_anim::{ease_strafe_yaw, strafe_body_offset, wrap_pi};
    let frame_dt = time.delta_secs();
    let now_ms = time.elapsed_secs_f64() * 1000.0;
    for (e, mut t, mut rm, speeds, twist, latched, rider, embodied, guid, granted, net, store) in
        &mut q
    {
        // Pushed off its lift this frame, it steps in the world from the next.
        if rider.as_ref().is_some_and(|r| r.left()) {
            continue;
        }
        let frame = match rider.as_deref() {
            None => MoverFrame::World,
            Some(r) => index
                .as_deref()
                .filter(|_| !embodied)
                .and_then(|i| decks.get(*i.0.get(&r.transport_guid)?).ok())
                .map_or(MoverFrame::Held, |at| MoverFrame::Deck {
                    guid: r.transport_guid,
                    at: *at,
                }),
        };
        // The window this mover steps: the frame's, or its rest past a move the tick fired in it.
        let step = match rm.fired_at_ms.take() {
            Some(fired) => {
                let rest = ((now_ms - fired) / 1000.0).clamp(0.0, time.delta().as_secs_f64());
                std::time::Duration::from_secs_f64(rest)
            }
            None => time.delta(),
        }
        // A window over 250 ms steps its last 250 and skips the rest (`0x616642` →
        // `0x61665f`, `0x615ae0`), which for a remote moves nothing.
        .min(std::time::Duration::from_millis(
            super::spline::TICK_WINDOW_MAX_MS,
        ));
        let dt = step.as_secs_f32();
        if benilla_assets::trace::enabled() {
            let silent = now_ms - rm.last_apply_ms;
            let moving = rm.flags & move_flags::ANY_MOVE != 0;
            if moving && rm.pending.is_empty() && silent > RUNAWAY_SILENCE_MS {
                let silent_s = (silent / 1000.0) as u32;
                if warned.insert(e, silent_s) != Some(silent_s) {
                    trace_runaway(e, &rm, now_ms, silent_s);
                }
            } else {
                warned.remove(&e);
            }
        }
        let s = speeds.map_or_else(MoveSpeeds::default, |u| u.0);
        let (prev, faced) = (rm.wow_pos, rm.orientation);
        // `modes` is the whole flags word and feeds the step's support; its gate reads only the
        // pose's bits.
        let modes = rm.flags | granted.map_or(0, |m| m.0);
        let owner = owner_of(store, |guid| {
            units.get(*index.as_deref()?.0.get(&guid)?).ok()
        });
        let reckoned = reckon(e, &rm, s, modes, owner, frame, step, Some(&world));
        if let Some((drop, zspeed)) = rm.keep_step(&reckoned) {
            landings.write(crate::creature_anim::HardLanding::new(e, drop, zspeed));
        }
        let Reckoned {
            mut pos,
            mut orientation,
            vertical_velocity,
            speed,
            held,
            ..
        } = reckoned;
        // The pre-fire reconcile toward the queued head, facing (armed by `0x619030`) and position
        // (`0x619090`); a teleport arms neither (`@0x61904b`, `@0x6190bb`).
        if let Some(ev) = rm.pending.front() {
            let remaining_s = ((ev.fire_ms - now_ms) / 1000.0) as f32;
            let target = frame
                .target(&ev.mv)
                .filter(|_| remaining_s > 0.0 && ev.mv.reconciles());
            if let Some((to, facing)) = target {
                orientation = facing_lerp(orientation, facing, dt, remaining_s);
                // Predicted from the pre-frame state to the fire-time.
                let (predicted, ..) = rm.advance_in(&frame, s, dt + remaining_s);
                let swimming = ev.mv.flags & move_flags::SWIMMING != 0;
                pos = reconcile_lerp(pos, predicted, to, swimming, dt, remaining_s);
            }
        }
        // A standing creature's facing is the display smoother's, its rows 2 to 9
        // ([`super::facing::drive_display_facing`]); only a moving one's is its mover's (row 1).
        let unit_flags = store.map_or(0, |s| s.0.unit_flags());
        let smoother_faces = super::facing::smoothed(net.map(|n| n.kind), unit_flags, false)
            && !super::facing::moving(false, Some(&rm));
        // A mouse-turning mover sends no turn flag, only facing packets, so a standing, grounded
        // mover's applied yaw latches the shuffle (the reference's display-facing latch,
        // `0x607ed0` to `+0xd58` `0x800`/`0x1000` to `0x712090`, anims 11 and 12).
        let grounded_still = rm.flags
            & (move_flags::ANY_MOVE
                | move_flags::TURN_LEFT
                | move_flags::TURN_RIGHT
                | move_flags::FALLING
                | move_flags::SWIMMING)
            == 0;
        let step = if grounded_still {
            wrap_pi(orientation - rm.orientation)
        } else {
            0.0
        };
        if smoother_faces {
            // The smoother's pump owns the latch.
        } else if step.abs() > super::facing::TURN_LATCH_BAND {
            commands.entity(e).insert(super::FacingStep(step));
        } else if latched {
            commands.entity(e).remove::<super::FacingStep>();
        }
        rm.wow_pos = pos;
        rm.orientation = orientation;
        rm.vertical_velocity = vertical_velocity;
        rm.speed = speed;
        // The deck carries the rider on from where the step left it. A pose the step left alone
        // stays the packet's own floats.
        if let (MoverFrame::Deck { at, .. }, Some(mut rider)) = (&frame, rider) {
            if pos != prev {
                rider.local_pos = crate::transport::off_the_world(at, wow_to_bevy(pos));
            }
            if orientation != faced {
                rider.local_orientation = orientation - frame.yaw();
            }
        }
        if benilla_assets::trace::enabled()
            && sampled
                .get(&e)
                .is_none_or(|t| now_ms - t >= REMOTE_TRACE_MS)
        {
            sampled.insert(e, now_ms);
            trace_remote(
                e,
                guid.map_or(0, |g| g.0),
                &rm,
                held,
                pos[2] - prev[2],
                now_ms,
            );
        }
        // Write only on change, so an idle crowd does not trip every `Changed<Transform>` gate.
        let translation = wow_to_bevy(pos);
        if t.translation != translation {
            t.translation = translation;
        }
        if smoother_faces {
            continue;
        }
        // The strafe body pose, as our own avatar's; swimming snaps the display facing to the aim
        // (`0x607ed0`'s `mov [esi+0xc94],[esi+0xc98]`).
        let swimming = rm.flags & move_flags::SWIMMING != 0;
        let offset = if swimming {
            0.0
        } else {
            strafe_body_offset(rm.flags)
        };
        let yaw = if offset != 0.0 {
            ease_strafe_yaw(yaw_of(t.rotation), orientation, offset, frame_dt)
        } else {
            orientation
        };
        // The swim body pitch from the reported pitch, as for our own avatar (`0x60a110`).
        let rotation = crate::creature_anim::swim_body_rotation(yaw, rm.flags, rm.pitch);
        if t.rotation != rotation {
            t.rotation = rotation;
        }
        if let Some(mut twist) = twist {
            let gap = wrap_pi(orientation - yaw);
            if twist.yaw_gap != gap {
                twist.yaw_gap = gap;
            }
        }
    }
}

/// A jump packet's ballistic seed: the vertical speed now (+Z up) and the frozen horizontal.
/// The wire `zspeed` is down-positive (the 1.12 client sends -7.955547 rising; vmangos sets
/// 7.958 up at `MovementHandler.cpp:322`), so the speed is `-zspeed - g * t`. `feather` picks
/// `[0x87d898]` = 7.0 over `[0x87d894]` = 60.148 (`0x7c5d20`, on the mover's `SAFE_FALL`).
pub(crate) fn jump_seed(jump: Option<JumpInfo>, fall_time: u32, feather: bool) -> (f32, [f32; 2]) {
    let terminal = if feather {
        crate::player::FEATHER_TERMINAL_VELOCITY
    } else {
        TERMINAL_VELOCITY
    };
    match jump {
        Some(j) => {
            let t = fall_time as f32 / 1000.0;
            let vertical = (-j.zspeed - GRAVITY * t).max(-terminal);
            (
                vertical,
                [j.cos_angle * j.xy_speed, j.sin_angle * j.xy_speed],
            )
        }
        None => (0.0, [0.0, 0.0]),
    }
}

/// The drop `D(t)` `fall_time` ms into an arc launched at `zspeed` (down-positive), `0x7c5e70`:
/// the parabola to the cap, then straight at it, the cap 7.0 under feather fall.
pub(in crate::net) fn fall_drop(zspeed: f32, fall_time: u32, feather: bool) -> f32 {
    let terminal = if feather {
        crate::player::FEATHER_TERMINAL_VELOCITY
    } else {
        TERMINAL_VELOCITY
    };
    let t = fall_time as f32 * 0.001;
    // `fall_step` is up-positive: its mean times `t` is the rise, the drop's negative.
    let (_, mean) = crate::player::mover::fall_step(-zspeed, t, terminal);
    -mean * t
}

/// One packet's step of the landing predictor: `(fall_start, descent)`, the descent
/// `start - landing` only on the `FALLING` to grounded edge with a known start. `packet` is an
/// airborne packet's start height ([`FallHeight::airborne`]), which each one re-derives, or a
/// grounded one's height.
pub(in crate::net) fn fall_arc_step(
    was_falling: bool,
    now_falling: bool,
    fall_start: Option<FallHeight>,
    packet: FallHeight,
) -> (Option<FallHeight>, Option<f32>) {
    match (was_falling, now_falling) {
        (false, true) => (Some(packet), None), // takeoff
        (true, true) => (Some(packet), None),  // still airborne: re-derived
        (true, false) => (None, fall_start.map(|start| start.drop_to(packet))), // landing edge
        (false, false) => (None, None),        // grounded
    }
}

impl RemoteMotion {
    /// Keeps a step's body and gives the word what the body's fall did in it, the reference's
    /// mover having the one word `+0x40`: a landing clears FALLING and FALLING_FAR (`0x7c6290`), a
    /// walk that lost its floor sets FALLING (`0x7c61f0`), the latch FALLING_FAR (`0x633240`). The
    /// next applied move's merge overrides it (`0x618de7`). Returns a landing's drop from the arc's
    /// start and its launch speed: the substep that lands runs the landing hook (`0x634260` →
    /// `0x61a820` → `0x602d00`), so the landing packet, meeting a grounded word, does not.
    fn keep_step(&mut self, step: &Reckoned) -> Option<(f32, f32)> {
        const FALL: u32 = move_flags::FALLING | move_flags::FALLING_FAR;
        self.body = step.body;
        let st = step.body?.body.st;
        let was = self.flags & move_flags::FALLING != 0;
        let falls = st.flags & move_flags::FALLING != 0;
        self.flags = (self.flags & !FALL) | (st.flags & FALL);
        if was == falls {
            return None;
        }
        self.arc = FallArc::default();
        if falls {
            self.jump_xy_vel = [st.f68 * st.f84, st.f6c * st.f84];
            self.fall_start = Some(match step.frame {
                MoverFrame::Deck { guid, at } => FallHeight {
                    world_z: st.f7c + at.translation.y,
                    aboard: Some((guid, st.f7c)),
                },
                _ => FallHeight {
                    world_z: st.f7c,
                    aboard: None,
                },
            });
            return None;
        }
        self.jump_xy_vel = [0.0; 2];
        // The body's own start and launch, which a struck ceiling moved (`0x633220`).
        self.fall_start.take().map(|_| (st.f7c - st.pos[2], st.fa0))
    }

    /// A lift's carrier push stopping this rider (`0x6345e3`-`0x634631`), its position already
    /// moved to the contact `at` (WoW): a fall from rest tried (`0x7c61c0`) and the transport left
    /// (`0x617100(0, 0)`) whether it started or not. `word` is the mover's whole flags word, the
    /// granted modes with the relayed; `deck` the deck's pose, by which the leave maps a fall's
    /// start and heading, kept in the deck's frame, out to the world (`0x7c6790` → `0x7c6620`).
    /// Returns whether the fall started.
    pub(crate) fn push_off_transport(
        &mut self,
        at: [f32; 3],
        deck: &Transform,
        speeds: MoveSpeeds,
        word: u32,
    ) -> bool {
        self.wow_pos = at;
        self.flags &= !move_flags::ON_TRANSPORT;
        self.fall_start = self.fall_start.map(|f| FallHeight {
            world_z: f.aboard.map_or(f.world_z, |(_, z)| z + deck.translation.y),
            aboard: None,
        });
        self.jump_xy_vel = turned(self.jump_xy_vel, yaw_of(deck.rotation));
        // The body was kept on the deck's frame, if at all: the next step rebuilds it here.
        self.body = None;
        self.start_fall(false, speeds, word, None)
    }

    /// Starts a fall where the mover stands: from rest (`0x7c61c0`), refused to a word with a bit
    /// of 0x203800, or for `launch` the jump `0x7c6230(0)`, refused to a falling or rooted one
    /// (`0x7c625c`). `word` is the whole flags word, `rider` the deck-local pose of a mover aboard,
    /// whose fall is the deck's. Returns whether it started.
    pub(super) fn start_fall(
        &mut self,
        launch: bool,
        speeds: MoveSpeeds,
        word: u32,
        rider: Option<&crate::transport::TransportRider>,
    ) -> bool {
        let refused = if launch {
            move_flags::FALLING | move_flags::ROOT
        } else {
            super::spline::FALL_REFUSED
        };
        if word & refused != 0 {
            return false;
        }
        let up = match launch {
            false => 0.0,
            true if word & move_flags::SWIMMING != 0 => crate::player::SWIM_JUMP_SPEED,
            true => crate::player::JUMP_SPEED,
        };
        // `0x7c61f0`: FALLING set, 0x200000 and 0x4000000 cleared, the clock zeroed, the launch
        // stored, the anchor at the current height; the speed `+0x84` kept along the held bits.
        let facing = rider.map_or(self.orientation, |r| r.local_orientation);
        self.jump_xy_vel = self.walk_velocity(speeds, facing);
        self.flags = (self.flags & 0xfbdf_ffff) | move_flags::FALLING;
        self.vertical_velocity = up;
        self.arc = FallArc { zspeed: -up, ms: 0 };
        self.fall_start = Some(FallHeight {
            world_z: self.wow_pos[2],
            aboard: rider.map(|r| (r.transport_guid, r.local_pos[2])),
        });
        self.body = None;
        true
    }

    /// A mover standing at `wow_pos` with no motion bits and no packets queued, for other
    /// modules' tests.
    #[cfg(test)]
    pub(crate) fn standing_for_test(wow_pos: [f32; 3]) -> Self {
        Self {
            wow_pos,
            orientation: 0.0,
            flags: 0,
            pitch: 0.0,
            speed: 0.0,
            vertical_velocity: 0.0,
            jump_xy_vel: [0.0; 2],
            fall_start: None,
            arc: Default::default(),
            pending: std::collections::VecDeque::new(),
            relay: RelayChain::default(),
            last_apply_ms: 0.0,
            last_apply_pos: wow_pos,
            fired_at_ms: None,
            body: None,
        }
    }

    /// Whether a scheduled move applies at arrival: due by the movement clock the last tick
    /// stamped ([`MoveTick`]), and the queue empty. The due test (`@0x618dd2`) reads that clock,
    /// so a move whose fire-time is past it waits for this frame's tick (`0x618dde`, queued by
    /// `0x618f20` → `0x6176a0`): an idle mover's always is, its re-base raising the fire to at or
    /// past the arrival (`0x618cfc`-`0x618d41`), and only a late moving one's can be due. Under
    /// that clock a due arrival never meets a non-empty queue; the empty-queue term keeps a Stop
    /// from being overwritten by an older queued move all the same.
    pub(crate) fn fires_at_arrival(&self, fire_ms: f64, tick: Option<f64>) -> bool {
        self.pending.is_empty() && tick.is_some_and(|t| fire_ms <= t)
    }

    /// The direction bits' axis at `orientation`, unnormalised (`0x7c5a20`): forward less back,
    /// left less right. Swimming, the forward axis is pitched: `0x7c5880` writes
    /// `(cosY cosP, sinY cosP, sinP)`; the strafe axis stays level.
    fn heading(flags: u32, pitch: f32, orientation: f32) -> [f32; 3] {
        let swimming = flags & move_flags::SWIMMING != 0;
        let (hp, vp) = if swimming {
            (pitch.cos(), pitch.sin())
        } else {
            (1.0, 0.0)
        };
        let (fwd, left) = (
            [orientation.cos(), orientation.sin()],
            [-orientation.sin(), orientation.cos()],
        );
        let mut fwd_amt = 0.0f32;
        if flags & move_flags::FORWARD != 0 {
            fwd_amt += 1.0;
        }
        if flags & move_flags::BACKWARD != 0 {
            fwd_amt -= 1.0;
        }
        let mut left_amt = 0.0f32;
        if flags & move_flags::STRAFE_LEFT != 0 {
            left_amt += 1.0;
        }
        if flags & move_flags::STRAFE_RIGHT != 0 {
            left_amt -= 1.0;
        }
        [
            fwd_amt * fwd[0] * hp + left_amt * left[0],
            fwd_amt * fwd[1] * hp + left_amt * left[1],
            fwd_amt * vp,
        ]
    }

    /// The velocity (yd/s, WoW x and y) the direction bits give on the ground at `orientation`:
    /// the speed `0x7c4c90(0)` along the heading `0x7c5a20` builds, zero with no direction bit
    /// ([`benilla_collision::assemble::Body::walk`]). Read as the ground's whatever the fall bit.
    pub(super) fn walk_velocity(&self, speeds: MoveSpeeds, orientation: f32) -> [f32; 2] {
        let flags = self.flags & !(move_flags::FALLING | move_flags::SWIMMING);
        let [dx, dy, _] = Self::heading(flags, 0.0, orientation);
        let len = dx.hypot(dy);
        if len <= 1.0e-4 {
            return [0.0; 2];
        }
        let base = crate::net::current_speed(&speeds, flags);
        [dx * base / len, dy * base / len]
    }

    /// The velocity (yd/s, WoW axes) of a swimmer's direction bits at `orientation`: the swim speed
    /// (`0x7c4c90`) along the pitched heading `0x7c5880` builds, zero with no direction bit.
    fn swim_velocity(&self, speeds: MoveSpeeds, orientation: f32) -> [f32; 3] {
        let v = Self::heading(self.flags, self.pitch, orientation);
        let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        if len <= 1.0e-4 {
            return [0.0; 3];
        }
        let base = crate::net::current_speed(&speeds, self.flags);
        v.map(|d| d * base / len)
    }

    /// [`Self::advance`] of a mover whose locked heading is in `frame`.
    fn advance_in(
        &self,
        frame: &MoverFrame,
        speeds: MoveSpeeds,
        dt: f32,
    ) -> ([f32; 3], f32, f32, f32) {
        let (mut pos, facing, vertical, speed) = self.advance(speeds, dt);
        if self.flags & move_flags::FALLING != 0 {
            let [x, y] = frame.turn_out(self.jump_xy_vel);
            pos[0] = self.wow_pos[0] + x * dt;
            pos[1] = self.wow_pos[1] + y * dt;
        }
        (pos, facing, vertical, speed)
    }

    /// One frame of dead-reckoning: `(position, facing, vertical speed, horizontal speed)`.
    pub(super) fn advance(&self, speeds: MoveSpeeds, dt: f32) -> ([f32; 3], f32, f32, f32) {
        // Airborne, the direction and turn flags are ignored.
        if self.flags & move_flags::FALLING != 0 {
            let mut pos = self.wow_pos;
            pos[0] += self.jump_xy_vel[0] * dt;
            pos[1] += self.jump_xy_vel[1] * dt;
            // The local mover's own fall step. `SAFE_FALL` is inside the server-authored merge
            // mask, so this word is the one `0x7c5d23` tests.
            let terminal = if self.flags & move_flags::SAFE_FALL != 0 {
                crate::player::FEATHER_TERMINAL_VELOCITY
            } else {
                TERMINAL_VELOCITY
            };
            let (vertical, mean_vy) =
                crate::player::mover::fall_step(self.vertical_velocity, dt, terminal);
            pos[2] += mean_vy * dt;
            let speed = self.jump_xy_vel[0].hypot(self.jump_xy_vel[1]);
            return (pos, self.orientation, vertical, speed);
        }

        // `TURN_LEFT` raises the facing.
        let mut turn = 0.0f32;
        if self.flags & move_flags::TURN_LEFT != 0 {
            turn += 1.0;
        }
        if self.flags & move_flags::TURN_RIGHT != 0 {
            turn -= 1.0;
        }
        let orientation = self.orientation + turn * speeds.turn_rate * dt;

        let [dx, dy, dz] = Self::heading(self.flags, self.pitch, orientation);
        let len = (dx * dx + dy * dy + dz * dz).sqrt();
        // `GetCurrentSpeed` (`0x7c4c90`), shared with the local controller; its walk arm
        // (`0x7c4d11`) comes before the run arm (`0x7c4d1d`), so a walking backpedal is a walk.
        let base = crate::net::current_speed(&speeds, self.flags);
        let mut pos = self.wow_pos;
        let speed = if len > 1.0e-4 {
            let step = base * dt / len; // normalized
            pos[0] += dx * step;
            pos[1] += dy * step;
            pos[2] += dz * step;
            base
        } else {
            0.0
        };
        // A swimmer's vertical is in the pitched axis, not a persisted velocity.
        (pos, orientation, 0.0, speed)
    }
}

/// A watched player standing in a building whose floor collider has not attached yet: a
/// flag-still mover is not integrated (`0x20ff`), so the missing floor cannot sink it.
#[cfg(test)]
mod under_floor {
    use avian3d::prelude::*;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::prelude::*;
    use bevy::time::Real;
    use std::time::Duration;

    use super::{extrapolate_remote_units, RelayChain, RemoteMotion};
    use crate::creature_anim::move_flags;
    use benilla_world::collision::ColliderEpoch;

    /// A building in Auberdine: terrain, the floor above it, and a wire Z a hair over the floor.
    const TERRAIN_Y: f32 = 6.98;
    const FLOOR_Y: f32 = 9.06;
    const WIRE_Y: f32 = 9.08;
    /// 60 fps.
    const FRAME: Duration = Duration::from_nanos(16_666_667);

    /// A 10x10 up-wound quad at `y`, a floor the one-sided down-cast stands on.
    fn floor_at(app: &mut App, y: f32) -> Entity {
        let verts = vec![
            Vec3::new(-5.0, y, -5.0),
            Vec3::new(5.0, y, -5.0),
            Vec3::new(5.0, y, 5.0),
            Vec3::new(-5.0, y, 5.0),
        ];
        app.world_mut()
            .spawn((
                RigidBody::Static,
                Collider::trimesh(verts, vec![[0u32, 2, 1], [0, 3, 2]]),
                Transform::default(),
            ))
            .id()
    }

    fn mover(flags: u32, wow_z: f32) -> RemoteMotion {
        RemoteMotion {
            wow_pos: [0.0, 0.0, wow_z],
            orientation: 0.0,
            flags,
            pitch: 0.0,
            speed: 0.0,
            vertical_velocity: 0.0,
            jump_xy_vel: [0.0; 2],
            fall_start: None,
            arc: Default::default(),
            pending: std::collections::VecDeque::new(),
            relay: RelayChain::default(),
            last_apply_ms: 0.0,
            last_apply_pos: [0.0, 0.0, wow_z],
            fired_at_ms: None,
            body: None,
        }
    }

    /// The terrain in, the building's floor not yet, and one mover at the wire's Z.
    fn half_arrived_world(flags: u32) -> (App, Entity) {
        let mut app = App::new();
        // `WorldCollision` needs the trace exclusions the world plugins would initialise.
        app.init_resource::<benilla_world::collision::MoverTraceExclusions>();
        app.add_plugins((
            MinimalPlugins,
            bevy::transform::TransformPlugin,
            bevy::asset::AssetPlugin::default(),
            bevy::scene::ScenePlugin,
            PhysicsPlugins::new(bevy::app::PostUpdate),
        ));
        app.add_message::<crate::creature_anim::HardLanding>();
        app.init_asset::<Mesh>().init_resource::<ColliderEpoch>();
        // An empty liquid world: no water anywhere.
        benilla_world::world_point::init_world_point_resources(app.world_mut());
        // `update()` never runs plugin `finish()`, where avian seats its diagnostics resources.
        app.finish();
        app.cleanup();
        floor_at(&mut app, TERRAIN_Y);
        let e = app
            .world_mut()
            .spawn((mover(flags, WIRE_Y), Transform::from_xyz(0.0, WIRE_Y, 0.0)))
            .id();
        app.update(); // seats Position/Rotation and the collider trees
        (app, e)
    }

    /// A standing creature's dead-reckoning leaves its facing to the display smoother
    /// ([`super::super::facing::drive_display_facing`]), which turns it from where it shows.
    #[test]
    fn a_standing_creatures_facing_is_left_to_the_smoother() {
        let (mut app, e) = half_arrived_world(0);
        let shown = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        app.world_mut().entity_mut(e).insert(crate::net::NetEntity {
            kind: benilla_protocol::EntityKind::Unit,
            display_id: None,
            scale: 1.0,
        });
        app.world_mut().get_mut::<Transform>(e).unwrap().rotation = shown;
        frames(&mut app, 3);
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().rotation,
            shown,
            "the mover's own facing, 0, does not snap it"
        );
    }

    fn frames(app: &mut App, n: usize) {
        for _ in 0..n {
            app.world_mut()
                .resource_mut::<Time<Real>>()
                .advance_by(FRAME);
            app.world_mut()
                .run_system_once(extrapolate_remote_units)
                .expect("extrapolate");
        }
    }

    fn z_of(app: &App, e: Entity) -> f32 {
        app.world().get::<RemoteMotion>(e).unwrap().wow_pos[2]
    }

    #[test]
    fn a_standing_mover_never_leaves_the_z_the_wire_gave_it() {
        let (mut app, e) = half_arrived_world(0);

        // Four seconds before the floor arrives.
        frames(&mut app, 240);
        assert_eq!(
            z_of(&app, e),
            WIRE_Y,
            "a flag-still mover is not integrated: no floor under us is OUR gap, not its business"
        );

        // The building's floor collider attaches, and stamps the world.
        floor_at(&mut app, FLOOR_Y);
        app.world_mut().resource_mut::<ColliderEpoch>().bump();
        app.update();

        // It was already standing on that floor.
        frames(&mut app, 60);
        assert_eq!(
            z_of(&app, e),
            WIRE_Y,
            "the floor arrived under a mover that was already standing on it"
        );
    }

    /// A runner with no floor in a moving frame's reach falls (`0x7c61f0`) onto the one 2.10 yd
    /// down and runs on, where a standing mover keeps the wire's height.
    #[test]
    fn a_moving_mover_still_meets_the_world() {
        let (mut app, e) = half_arrived_world(move_flags::FORWARD);
        app.world_mut().entity_mut(e).insert(crate::net::UnitSpeeds(
            benilla_protocol::events::MoveSpeeds {
                run: 2.0,
                ..Default::default()
            },
        ));
        frames(&mut app, 10);
        let rm = app.world().get::<RemoteMotion>(e).unwrap();
        assert_ne!(rm.flags & move_flags::FALLING, 0, "it falls");

        // Two seconds in all, still over the 10x10 quad.
        frames(&mut app, 110);
        let rm = app.world().get::<RemoteMotion>(e).unwrap();
        let [x, _, z] = rm.wow_pos;
        assert!((x - 4.0).abs() < 0.05, "it ran on at 2 yd/s (x={x:.3})");
        assert!((z - TERRAIN_Y).abs() < 0.05, "on the terrain (z={z:.3})");
        assert_eq!(rm.flags, move_flags::FORWARD, "and landed");
    }

    /// A moving mover with ground inside the election's reach is put on it.
    #[test]
    fn a_moving_mover_is_still_settled_onto_ground_it_can_see() {
        let (mut app, e) = half_arrived_world(move_flags::FORWARD);
        // At 2 yd/s a frame travels 0.033 yd and reaches `0.033 * 1.8494 + 1/36` = 0.089 yd down.
        app.world_mut().entity_mut(e).insert(crate::net::UnitSpeeds(
            benilla_protocol::events::MoveSpeeds {
                walk: 2.0,
                run: 2.0,
                run_back: 2.0,
                swim: 2.0,
                swim_back: 2.0,
                turn_rate: 0.0,
            },
        ));
        // A floor 0.06 under the wire Z: past the standing slack (0.028), inside the moving reach.
        floor_at(&mut app, WIRE_Y - 0.06);
        app.world_mut().resource_mut::<ColliderEpoch>().bump();
        app.update();
        frames(&mut app, 4);
        let z = z_of(&app, e);
        assert!(
            z < WIRE_Y,
            "the floor is inside a moving frame's reach, so the election still settles the body \
             onto it — only the no-FLOOR drop is declined, never the resolve (z={z:.3})"
        );
        assert!(
            z > WIRE_Y - 0.5,
            "…and it settles ONTO that floor rather than carrying on down (z={z:.3})"
        );
    }

    /// A frame past 250 ms steps 250 of it and skips the rest (`0x616642` → `0x61665f`,
    /// `0x615ae0`), so a one-second hitch moves a runner as far as a quarter second does.
    #[test]
    fn a_long_frame_steps_its_last_quarter_second() {
        let run = |window: Duration| {
            let (mut app, e) = half_arrived_world(move_flags::FORWARD);
            app.world_mut().entity_mut(e).insert(crate::net::UnitSpeeds(
                benilla_protocol::events::MoveSpeeds {
                    walk: 2.0,
                    run: 2.0,
                    run_back: 2.0,
                    swim: 2.0,
                    swim_back: 2.0,
                    turn_rate: 0.0,
                },
            ));
            floor_at(&mut app, FLOOR_Y);
            app.world_mut().resource_mut::<ColliderEpoch>().bump();
            app.update();
            let x0 = app.world().get::<RemoteMotion>(e).unwrap().wow_pos[0];
            app.world_mut()
                .resource_mut::<Time<Real>>()
                .advance_by(window);
            app.world_mut()
                .run_system_once(extrapolate_remote_units)
                .expect("extrapolate");
            app.world().get::<RemoteMotion>(e).unwrap().wow_pos[0] - x0
        };
        let quarter = run(Duration::from_millis(250));
        assert!(
            (quarter - 0.5).abs() < 1.0e-3,
            "a quarter second at 2 yd/s runs half a yard: {quarter}"
        );
        assert_eq!(run(Duration::from_secs(1)), quarter);
    }

    /// The lever sinks a standing mover; it runs only with the env var set, since the lever is a
    /// process-wide `OnceLock`.
    #[test]
    fn the_lever_reproduces_the_sink() {
        if !super::idle_gate_disabled() {
            return; // WOW_REMOTE_IDLE_GATE=off cargo test -p benilla-app the_lever_reproduces
        }
        let (mut app, e) = half_arrived_world(0);
        frames(&mut app, 240);
        // `-- --nocapture` prints the depth.
        println!(
            "idle gate off, 240 frames: z={:.4} (wire {WIRE_Y})",
            z_of(&app, e)
        );
        assert!(
            z_of(&app, e) < TERRAIN_Y + 0.1,
            "with the idle gate off, a standing mover sinks onto the terrain under the building"
        );
    }
}

/// A remote mover stepped on its own reference body ([`super::reckon`]).
#[cfg(test)]
mod on_its_body {
    use avian3d::prelude::*;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::prelude::*;
    use std::time::Duration;

    use super::{reckon, FallHeight, MoverWorld, RelayChain, RemoteMotion};
    use crate::creature_anim::move_flags;
    use crate::player::{MoverOwner, GRAVITY};
    use benilla_protocol::MoveSpeeds;

    /// 60 fps.
    const FRAME: Duration = Duration::from_nanos(16_666_667);
    const PLAYER: MoverOwner = MoverOwner {
        driven: true,
        ghost: false,
    };

    /// A headless world from a `(x, height)` polyline along WoW x (Bevy x), extruded 3 yd either
    /// side, every face wound up and back at a body coming from −x.
    fn world_from_profile(profile: &[(f32, f32)]) -> App {
        const W: f32 = 3.0;
        let mut app = App::new();
        app.init_resource::<benilla_world::collision::MoverTraceExclusions>();
        app.add_plugins((
            MinimalPlugins,
            bevy::transform::TransformPlugin,
            bevy::asset::AssetPlugin::default(),
            bevy::scene::ScenePlugin,
            PhysicsPlugins::new(bevy::app::PostUpdate),
        ));
        app.add_message::<crate::creature_anim::HardLanding>();
        app.init_asset::<Mesh>();
        benilla_world::world_point::init_world_point_resources(app.world_mut());
        let (mut verts, mut tris) = (Vec::new(), Vec::new());
        for w in profile.windows(2) {
            let (&(x0, y0), &(x1, y1)) = (&w[0], &w[1]);
            let b = verts.len() as u32;
            // WoW x is Bevy −z: the profile turned a quarter about up, which keeps the winding.
            verts.extend([
                Vec3::new(-W, y0, -x0),
                Vec3::new(-W, y1, -x1),
                Vec3::new(W, y1, -x1),
                Vec3::new(W, y0, -x0),
            ]);
            tris.extend([[b, b + 2, b + 1], [b, b + 3, b + 2]]);
        }
        app.world_mut().spawn((
            RigidBody::Static,
            Collider::trimesh(verts, tris),
            Transform::default(),
        ));
        app.finish();
        app.cleanup();
        app.update();
        app
    }

    fn speeds() -> MoveSpeeds {
        MoveSpeeds {
            walk: 2.5,
            run: 7.0,
            run_back: 4.5,
            swim: 4.0,
            swim_back: 0.0,
            turn_rate: std::f32::consts::PI,
        }
    }

    fn mover(flags: u32, wow_pos: [f32; 3]) -> RemoteMotion {
        RemoteMotion {
            wow_pos,
            orientation: 0.0,
            flags,
            pitch: 0.0,
            speed: 0.0,
            vertical_velocity: 0.0,
            jump_xy_vel: [0.0; 2],
            fall_start: None,
            arc: Default::default(),
            pending: std::collections::VecDeque::new(),
            relay: RelayChain::default(),
            last_apply_ms: 0.0,
            last_apply_pos: wow_pos,
            fired_at_ms: None,
            body: None,
        }
    }

    /// `n` frames of `rm`'s step, kept as [`super::extrapolate_remote_units`] keeps them.
    fn step(app: &mut App, rm: RemoteMotion, owner: MoverOwner, n: usize) -> RemoteMotion {
        step_by(app, rm, owner, vec![FRAME; n])
    }

    /// `rm`'s step over each of `frames` in turn.
    fn step_by(
        app: &mut App,
        mut rm: RemoteMotion,
        owner: MoverOwner,
        frames: Vec<Duration>,
    ) -> RemoteMotion {
        app.world_mut()
            .run_system_once(move |world: MoverWorld| {
                for &frame in &frames {
                    let r = reckon(
                        Entity::PLACEHOLDER,
                        &rm,
                        speeds(),
                        rm.flags,
                        owner,
                        super::MoverFrame::World,
                        frame,
                        Some(&world),
                    );
                    rm.keep_step(&r);
                    rm.wow_pos = r.pos;
                    rm.orientation = r.orientation;
                    rm.vertical_velocity = r.vertical_velocity;
                    rm.speed = r.speed;
                }
                rm.clone()
            })
            .unwrap()
    }

    /// The reconcile takes a queued move's deck-local pose out by the deck, and only for a move of
    /// the mover's own transport (`0x619054`, `0x6190c5`); a late one's catch-up steps aboard too.
    #[test]
    fn a_riders_queued_and_late_moves_are_its_decks() {
        use super::MoverFrame;
        let at = Transform::from_xyz(3.0, 0.0, 0.0)
            .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2));
        let deck = MoverFrame::Deck { guid: 9, at };
        let mv = |guid: Option<u64>| super::super::relay::RelayMove {
            wire_ms: 0,
            position: [100.0; 3],
            orientation: 0.0,
            flags: 0,
            pitch: 0.0,
            fall_time: 0,
            jump: None,
            transport: guid.map(|guid| benilla_protocol::TransportPose {
                guid,
                pos: benilla_protocol::wire::Vector3d {
                    x: 2.0,
                    y: 0.0,
                    z: 1.0,
                },
                orientation: 0.5,
            }),
            verb: benilla_protocol::RelayVerb::Pose,
        };
        // Bevy x 3 is WoW y −3, and the deck's +x is the world's +y.
        let (pos, yaw) = deck.target(&mv(Some(9))).expect("its own deck's");
        let want = [0.0, -1.0, 1.0];
        assert!(pos.iter().zip(want).all(|(a, b)| (a - b).abs() < 1.0e-5));
        assert!((yaw - 0.5 - std::f32::consts::FRAC_PI_2).abs() < 1.0e-5);
        assert!(deck.target(&mv(Some(8))).is_none() && deck.target(&mv(None)).is_none());
        assert!(MoverFrame::World.target(&mv(Some(9))).is_none());
        assert_eq!(MoverFrame::World.target(&mv(None)), Some(([100.0; 3], 0.0)));

        // Falling with a direction held, 100 ms late: along the deck-local heading.
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        let mut rm = mover(move_flags::FALLING | move_flags::FORWARD, [0.0, 0.0, 9.0]);
        rm.jump_xy_vel = [5.0, 0.0];
        let rm = app
            .world_mut()
            .run_system_once(
                move |world: MoverWorld,
                      mut landings: MessageWriter<crate::creature_anim::HardLanding>| {
                    let mut late = |frame| {
                        let mut rm = rm.clone();
                        let word = rm.flags;
                        super::catch_up(
                            Entity::PLACEHOLDER,
                            &mut rm,
                            100.0,
                            speeds(),
                            word,
                            PLAYER,
                            frame,
                            Some(&world),
                            &mut landings,
                        )
                        .then_some(rm.wow_pos)
                    };
                    (late(deck), late(MoverFrame::Held))
                },
            )
            .unwrap();
        let pos = rm.0.expect("stepped");
        assert!(
            pos[0].abs() < 1.0e-3 && (pos[1] - 0.5).abs() < 1.0e-3,
            "{pos:?}"
        );
        assert!(rm.1.is_none(), "no deck to step on");
    }

    /// The arc flies on the body (`0x634040` → `0x635b00`), which lands where the world stops it
    /// and ends its own fall before the server's landing arrives.
    #[test]
    fn a_falling_remote_lands_on_the_floor_on_its_own_body() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        let rm = step(
            &mut app,
            mover(move_flags::FALLING, [0.0, 0.0, 2.0]),
            PLAYER,
            60,
        );
        assert!(
            rm.wow_pos[2].abs() < 1.0e-3,
            "a 2 yd drop ends standing on the floor: z {}",
            rm.wow_pos[2]
        );
        assert_eq!(rm.flags, 0, "the landing ended the fall");
        assert_eq!(rm.vertical_velocity, 0.0, "a landed body falls no more");
    }

    const FAR: u32 = move_flags::FALLING_FAR;

    /// The landing clears the fall from the mover's own word (`0x7c6290`), so its turn bits act
    /// again before any packet says so.
    #[test]
    fn a_remotes_own_landing_ends_the_fall_in_its_word() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        let word = move_flags::FALLING | move_flags::TURN_LEFT;
        let falling = mover(word, [0.0, 0.0, 2.0]);
        let mid = step(&mut app, falling.clone(), PLAYER, 10);
        assert_eq!((mid.flags, mid.orientation), (word, 0.0), "in the air");
        let down = step(&mut app, falling, PLAYER, 60);
        assert_eq!(down.flags, move_flags::TURN_LEFT);
        assert!(down.orientation > 0.5, "it turns: {}", down.orientation);
    }

    /// A run off a ledge starts the fall in the word (`0x7c61f0`) at the run's velocity, from the
    /// height it stood at, and half a second in it is falling far (`0x633280`).
    #[test]
    fn a_remotes_step_off_a_ledge_starts_the_fall_in_its_word() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (0.0, 0.0), (0.05, -40.0), (40.0, -40.0)]);
        let run = mover(move_flags::FORWARD, [-1.0, 0.0, 0.0]);
        let mut off = run;
        for _ in 0..30 {
            off = step(&mut app, off, PLAYER, 1);
            if off.flags & move_flags::FALLING != 0 {
                break;
            }
        }
        assert_eq!(off.flags, move_flags::FORWARD | move_flags::FALLING);
        let [x, y] = off.jump_xy_vel;
        assert!((x - 7.0).abs() < 1.0e-3 && y == 0.0, "{x} {y}");
        let start = off.fall_start.expect("a start height").world_z;
        let fallen = start - off.wow_pos[2];
        assert!(
            (0.0..0.01).contains(&fallen),
            "from where it stood: {fallen}"
        );
        let far = step(&mut app, off, PLAYER, 40);
        assert_ne!(far.flags & FAR, 0, "{:#x}", far.flags);
    }

    /// A jump falls far a ninth of a yard under its launch (`0x633259`), not under where the last
    /// packet met it: here 100 ms up the arc.
    #[test]
    fn a_relayed_jump_falls_far_only_below_its_launch() {
        const UP: f32 = 7.955_547;
        let mut app = world_from_profile(&[(-20.0, -40.0), (20.0, -40.0)]);
        let mut rm = mover(
            move_flags::FALLING,
            [0.0, 0.0, -super::fall_drop(-UP, 100, false)],
        );
        rm.arc = super::FallArc {
            zspeed: -UP,
            ms: 100,
        };
        rm.vertical_velocity = UP - GRAVITY * 0.1;
        rm.fall_start = Some(FallHeight {
            world_z: 0.0,
            aboard: None,
        });
        let mut latched = false;
        for _ in 0..70 {
            rm = step(&mut app, rm, PLAYER, 1);
            latched |= rm.wow_pos[2] < -1.0 / 9.0;
            assert_eq!(rm.flags & FAR != 0, latched, "at {}", rm.wow_pos[2]);
        }
        assert!(latched, "it got there");
    }

    /// The step that lands runs the landing hook (`0x602d00`) with the drop from the arc's start,
    /// and the landing packet after it finds the word grounded and runs none.
    #[test]
    fn a_remotes_landing_is_reported_once_by_its_own_step() {
        use crate::creature_anim::HardLanding;
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(FRAME))
            .add_systems(Update, super::extrapolate_remote_units);
        let mut falling = mover(move_flags::FALLING, [0.0, 0.0, 15.0]);
        falling.fall_start = Some(FallHeight {
            world_z: 15.0,
            aboard: None,
        });
        let e = app.world_mut().spawn((Transform::default(), falling)).id();
        let mut drops = Vec::new();
        for _ in 0..120 {
            app.update();
            let mut m = app.world_mut().resource_mut::<Messages<HardLanding>>();
            drops.extend(m.drain().map(|l| l.descent));
        }
        assert_eq!(drops.len(), 1, "{drops:?}");
        assert!((drops[0] - 15.0).abs() < 1.0e-2, "{drops:?}");

        // A jump's counts its climb too (`0x7c60e9`), by its own step or by the packet.
        const UP: f32 = 7.955_547;
        let climb = UP * UP / (2.0 * GRAVITY);
        let jump = || {
            let mut rm = mover(move_flags::FALLING, [0.0, 0.0, 12.0]);
            rm.arc = super::FallArc { zspeed: -UP, ms: 0 };
            rm.vertical_velocity = UP;
            rm.fall_start = Some(FallHeight {
                world_z: 12.0,
                aboard: None,
            });
            rm
        };
        let jumper = app.world_mut().spawn((Transform::default(), jump())).id();
        let mut drops = Vec::new();
        for _ in 0..150 {
            app.update();
            let mut m = app.world_mut().resource_mut::<Messages<HardLanding>>();
            drops.extend(m.drain().filter(|l| l.entity == jumper).map(|l| l.descent));
        }
        assert_eq!(drops.len(), 1, "{drops:?}");
        assert!((drops[0] - 12.0 - climb).abs() < 1.0e-2, "{drops:?}");
        app.world_mut().despawn(jumper);
        let by_packet = app.world_mut().spawn((Transform::default(), jump())).id();

        let landed = super::super::relay::RelayMove {
            wire_ms: 0,
            position: [0.0; 3],
            orientation: 0.0,
            flags: 0,
            pitch: 0.0,
            fall_time: 0,
            jump: None,
            transport: None,
            verb: benilla_protocol::RelayVerb::Pose,
        };
        let on_floor = landed.clone();
        app.world_mut()
            .run_system_once(
                move |mut q: Query<&mut RemoteMotion>,
                      mut commands: Commands,
                      mut landings: MessageWriter<HardLanding>| {
                    let mut rm = q.get_mut(e).unwrap();
                    super::apply_move(
                        e,
                        &landed,
                        &mut rm,
                        speeds(),
                        0.0,
                        &mut commands,
                        &mut landings,
                    );
                },
            )
            .unwrap();
        assert!(app.world().resource::<Messages<HardLanding>>().is_empty());

        app.world_mut()
            .run_system_once(
                move |mut q: Query<&mut RemoteMotion>,
                      mut commands: Commands,
                      mut landings: MessageWriter<HardLanding>| {
                    let mut rm = q.get_mut(by_packet).unwrap();
                    super::apply_move(
                        by_packet,
                        &on_floor,
                        &mut rm,
                        speeds(),
                        0.0,
                        &mut commands,
                        &mut landings,
                    );
                },
            )
            .unwrap();
        let mut m = app.world_mut().resource_mut::<Messages<HardLanding>>();
        let drops: Vec<_> = m.drain().map(|l| l.descent).collect();
        assert_eq!(drops.len(), 1, "{drops:?}");
        assert!((drops[0] - 12.0 - climb).abs() < 1.0e-3, "{drops:?}");
    }

    /// A swimmer's stroke goes through the world (`0x6341b6` → `0x634640`): a wall stops it, the
    /// bed holds it up and it slides on along it, and the water's surface caps its climb. With
    /// nothing in its way it swims its pitched heading at the swim speed.
    #[test]
    fn a_swimming_remote_is_stopped_by_walls_the_bed_and_the_surface() {
        use benilla_world::liquid::{LiquidSource, WaterChunkInfo};
        let mut app = world_from_profile(&[(-20.0, 0.0), (5.0, 0.0), (5.0, 10.0)]);
        let surface = 6.0;
        app.world_mut().spawn(WaterChunkInfo::new(
            LiquidSource::AdtChunk,
            benilla_formats::LiquidKind::Still,
            [2, 2],
            vec![
                [-20.0, -3.0, surface],
                [5.0, -3.0, surface],
                [-20.0, 3.0, surface],
                [5.0, 3.0, surface],
            ],
            vec![true],
        ));
        benilla_world::world_point::index_spawned_liquids(app.world_mut());
        let mut swim = |from: [f32; 3], pitch: f32, frames: usize| {
            let mut rm = mover(move_flags::FORWARD | move_flags::SWIMMING, from);
            rm.pitch = pitch;
            step(&mut app, rm, PLAYER, frames).wow_pos
        };
        let free = swim([-10.0, 0.0, 2.0], 0.5, 30);
        let (sin, cos) = 0.5f32.sin_cos();
        assert!((free[0] - (-10.0 + 2.0 * cos)).abs() < 0.02, "{free:?}");
        assert!((free[2] - (2.0 + 2.0 * sin)).abs() < 0.02, "{free:?}");

        let wall = swim([3.0, 0.0, 2.0], 0.0, 120);
        let stop = 5.0 - crate::player::CAPSULE_RADIUS;
        assert!((wall[0] - stop).abs() < 0.02, "at the wall: {wall:?}");

        let bed = swim([-10.0, 0.0, 1.0], -0.6, 120);
        assert!(bed[2].abs() < 0.02, "on the bed: {bed:?}");
        assert!(bed[0] > -9.0, "and on along it: {bed:?}");

        let up = swim([-10.0, 0.0, 3.0], 1.0, 120);
        let rest =
            surface - crate::player::swim_enter_depth(crate::player::DEFAULT_COLLISION_HEIGHT);
        assert!(
            (up[2] - rest).abs() < 0.02,
            "at the rest line {rest}: {up:?}"
        );
    }

    /// The tick runs whole ms (`0x61662f`): a frame under one moves nothing and its fraction
    /// carries, so two 0.6 ms frames move a runner one ms of its run, no more and no less.
    #[test]
    fn a_remote_runs_whole_ms_and_carries_the_rest() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        let sub = Duration::from_micros(600);
        let rm = step_by(
            &mut app,
            mover(move_flags::FORWARD, [0.0; 3]),
            PLAYER,
            vec![sub],
        );
        assert_eq!(rm.wow_pos[0], 0.0, "under a ms nothing steps");
        let rm = step_by(&mut app, rm, PLAYER, vec![sub]);
        assert!(
            (rm.wow_pos[0] - 0.007).abs() < 1.0e-5,
            "1.2 ms runs 1 ms at 7 yd/s: {}",
            rm.wow_pos[0]
        );
    }

    /// A unit no player drives (feared, charmed, confused: `0x5fa550` false) steps with 2.0, not
    /// its `+0xb8` (`0x617430`), so it runs up a 1.5 yd riser a player-driven one stops at.
    #[test]
    fn a_remote_no_player_drives_steps_two_yards() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (5.0, 0.0), (5.0, 1.5), (20.0, 1.5)]);
        let run = |app: &mut App, driven: bool| {
            let owner = MoverOwner {
                driven,
                ghost: false,
            };
            step(app, mover(move_flags::FORWARD, [3.0, 0.0, 0.0]), owner, 60).wow_pos
        };
        let driven = run(&mut app, true);
        let feared = run(&mut app, false);
        assert!(
            driven[0] < 5.0 && driven[2] < 0.01,
            "a player-driven unit stops at the riser: {driven:?}"
        );
        assert!(
            feared[0] > 6.0 && (feared[2] - 1.5).abs() < 0.01,
            "a unit no player drives steps up it: {feared:?}"
        );
    }

    /// The facts a remote's mover reads off its unit (`0x5fa550`, `0x631640`-`0x631656`): a player
    /// drives its own mover unless feared, confused or move-disabled; a creature's is driven only
    /// through a possession by a driven player; the ghost bit counts on a player alone.
    #[test]
    fn a_remotes_mover_reads_its_driver_and_ghost_off_its_unit() {
        use benilla_protocol::field::{FIELD_PLAYER_FLAGS, FIELD_UNIT_FLAGS};
        use benilla_protocol::ObjectFields;
        const TYPE: u16 = 2;
        let player = |flags: u32, pflags: u32| {
            crate::net::ObjectStore(ObjectFields::from_pairs(&[
                (TYPE, 0x19),
                (FIELD_UNIT_FLAGS, flags),
                (FIELD_PLAYER_FLAGS, pflags),
            ]))
        };
        let creature = crate::net::ObjectStore(ObjectFields::from_pairs(&[
            (TYPE, 0x09),
            (FIELD_PLAYER_FLAGS, 0x10),
        ]));
        let owner = |s: &crate::net::ObjectStore| super::owner_of(Some(s), |_| None);
        assert_eq!(owner(&player(0, 0)), PLAYER);
        assert!(!owner(&player(0x0080_0000, 0)).driven, "fleeing");
        assert!(!owner(&player(0x0040_0000, 0)).driven, "confused");
        assert!(owner(&player(0, 0x10)).ghost, "a ghost player");
        assert_eq!(
            owner(&creature),
            MoverOwner {
                driven: false,
                ghost: false
            },
            "a creature: nobody drives it, and its ghost bit is no player's"
        );
        assert_eq!(super::owner_of(None, |_| None), PLAYER, "no descriptor yet");
    }

    /// Over a world not loaded the step's world query fails, and the reference skips the time
    /// (`0x634154` → `0x615ae0`): a running remote stands where it was.
    #[test]
    fn an_unloaded_world_leaves_a_running_remote_where_it_was() {
        let mut app = world_from_profile(&[(-20.0, 0.0), (20.0, 0.0)]);
        app.insert_resource(benilla_world::terrain_stream::TerrainResidency::with_tiles(
            [],
        ));
        let rm = step(
            &mut app,
            mover(move_flags::FORWARD, [3.0, 0.0, 0.0]),
            PLAYER,
            30,
        );
        assert_eq!(rm.wow_pos, [3.0, 0.0, 0.0], "no tile under it is resident");
    }
}
