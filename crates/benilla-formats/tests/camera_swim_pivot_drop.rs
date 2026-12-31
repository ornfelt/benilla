//! The camera's swim framing pivot. Per frame `0x50f880` picks one of three presets: `cam+0x124`
//! while swimming (movement flag `0x200000`), else `cam+0x11c` or `cam+0x120` split on
//! `cam+0x198 < 1.8315`. `0x50ca90` builds all three from `attach17.z + 0.0972`, lowers `+0x124` by
//! `S * (Stand.max.z - Swim.max.z)` over the `0x711a20` boxes of sequences 0 and 42 (`0x50cccf`,
//! `0x50ccde`, `0x50ccf6`), and `+0x11c` by the stand state's pose. For a standing Human Male at
//! scale 1 the binary gives `+0x11c = +0x120 = 1.9002692`, `+0x124 = 1.5120120`.

use benilla_formats::{load_m2_bounds, open_chain};

/// The presets' base above attachment 17: `0.0972222` in the reference (`[0x808ab0]`), `0.0972`
/// in `entities::display::build_parts`. The 0.02 mm gap is why the presets get a 1e-4 window.
const PIVOT_BASE: f32 = 0.0972;

#[test]
fn the_swim_preset_is_the_stand_minus_swim_sequence_box_delta() {
    let data = benilla_formats::wow_data_or_skip!();
    let mut chain = open_chain(&data).expect("open chain");

    let b = load_m2_bounds(&mut chain, "Character\\Human\\Male\\HumanMale.mdx")
        .expect("bounds HumanMale");
    let standing = b.pivot_z.expect("HumanMale authors attachment 17") + PIVOT_BASE;

    assert!(
        (b.swim_pivot_drop - 0.3882572).abs() < 1e-5,
        "HumanMale swim_pivot_drop {:.7} should be the reference's 1.9002692 − 1.5120120 = 0.3882572",
        b.swim_pivot_drop
    );
    assert!(
        (standing - 1.9002692).abs() < 1e-4,
        "HumanMale standing preset {standing:.7} should be the reference's cam+0x11c 1.9002692"
    );
    assert!(
        (standing - b.swim_pivot_drop - 1.512_012).abs() < 1e-4,
        "HumanMale swim preset {:.7} should be the reference's cam+0x124 1.5120120",
        standing - b.swim_pivot_drop
    );
}

#[test]
fn the_drop_is_per_model_and_zero_for_a_body_with_no_swim_sequence() {
    let data = benilla_formats::wow_data_or_skip!();
    let mut chain = open_chain(&data).expect("open chain");

    // (model, the drop measured off the shipped M2); how far the swim pose sinks is per skeleton.
    let cases = [
        ("Character\\Human\\Male\\HumanMale.mdx", 0.3882571_f32),
        ("Character\\Tauren\\Male\\TaurenMale.mdx", 0.4236124),
        ("Character\\NightElf\\Female\\NightElfFemale.mdx", 0.1288066),
        // No Swim sequence: the reference's both-present guard (`0x711960` on 0 and 0x2a at
        // `0x50cc43`/`0x50cc4f`) keeps the standing preset.
        ("Creature\\Chicken\\Chicken.mdx", 0.0),
    ];

    for (path, drop) in cases {
        let b = load_m2_bounds(&mut chain, path).unwrap_or_else(|e| panic!("bounds {path}: {e}"));
        assert!(
            (b.swim_pivot_drop - drop).abs() < 1e-5,
            "{path}: swim_pivot_drop {:.7} should be {drop:.7}",
            b.swim_pivot_drop
        );
        let standing = b.pivot_z.map(|z| z + PIVOT_BASE).unwrap_or(0.0);
        assert!(
            b.swim_pivot_drop >= 0.0 && b.swim_pivot_drop < standing,
            "{path}: a swim drop of {:.7} against a standing preset of {standing:.7} is not a dip",
            b.swim_pivot_drop
        );
    }
}

/// The near preset `+0x11c` drops by the pose's box in the same way (`0x50cdeb`), by stand state.
#[test]
fn the_near_preset_drops_by_the_stand_states_pose() {
    let data = benilla_formats::wow_data_or_skip!();
    let mut chain = open_chain(&data).expect("open chain");
    let mut drops = |path: &str| {
        load_m2_bounds(&mut chain, path)
            .unwrap_or_else(|e| panic!("bounds {path}: {e}"))
            .posture_pivot_drops
    };

    // Stand's max.z 2.0109205 less Sit's 0.9910778, and so on. The model authors no Dead (6).
    let human = [
        0.0, 1.0198427, 0.0, 1.5726941, 0.629148, 0.5302136, 0.2996309, 0.0, 0.8283575,
    ];
    let got = drops("Character\\Human\\Male\\HumanMale.mdx");
    for (state, (got, want)) in got.iter().zip(human).enumerate() {
        assert!(
            (got - want).abs() < 1e-5,
            "state {state}: {got}, not {want}"
        );
    }
    assert_eq!(drops("Creature\\Chicken\\Chicken.mdx"), [0.0; 9]);
}

/// The far and near presets drop to the rider's Mount pose (`0x50ce03`), and all three gain the
/// mount's attachment 0, less its sink from Stand to Fly on a taxi (`0x50cf74`): in its Fly pose the
/// Gryphon carries the seat some 2 yd lower.
#[test]
fn a_rider_drops_to_its_seat_and_a_mount_gives_the_seats_height() {
    let data = benilla_formats::wow_data_or_skip!();
    let mut chain = open_chain(&data).expect("open chain");
    let mut bounds = |path: &str| {
        load_m2_bounds(&mut chain, path).unwrap_or_else(|e| panic!("bounds {path}: {e}"))
    };
    let near = |got: f32, want: f32| assert!((got - want).abs() < 1e-5, "{got}, not {want}");

    let human = bounds("Character\\Human\\Male\\HumanMale.mdx");
    near(human.mounted_pivot_drop, 0.9517939);
    // A mount by its seat and its sink; the horse has no Fly sequence.
    for (path, seat, sink) in [
        ("Creature\\RidingHorse\\RidingHorse.mdx", 1.8657155, 0.0),
        ("Creature\\Gryphon\\Gryphon.mdx", 1.5676198, 2.486274),
    ] {
        let mount = bounds(path);
        near(mount.seat_z.expect("a mount authors attachment 0"), seat);
        near(mount.fly_seat_drop, sink);
    }
}

/// A model without attachment 17 takes 0.9 of its collision box (`0x50cbf5`), not of the box that
/// spans its animations, and the file's upper corner comes first: -2.0833333, under any floor.
#[test]
fn a_model_without_a_neck_takes_the_collision_box() {
    let data = benilla_formats::wow_data_or_skip!();
    let mut chain = open_chain(&data).expect("open chain");
    let path = "Creature\\AncientProtector\\AncientProtector.mdx";
    let b = load_m2_bounds(&mut chain, path).unwrap_or_else(|e| panic!("bounds {path}: {e}"));
    assert_eq!(b.pivot_z, None);
    assert!(
        (b.camera_pivot_z() + 1.875).abs() < 1e-5,
        "{}",
        b.camera_pivot_z()
    );
}
