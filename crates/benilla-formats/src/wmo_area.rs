//! `WMOAreaTable.dbc`, a WMO interior's audio identity per building and per group; the Northshire
//! Abbey chant is its whole-WMO row's `ZoneIntroMusicTable` 221. Rows key on the root's
//! `MOHD.wmoID`, the placement's `MODF.nameSet` and each group's `MOGP.uniqueID` (`+0x38`), with
//! `WMOGroupID` `-1` for the whole-WMO row; the `AreaName` block starts at column 11 of 20.

use std::collections::HashMap;

use anyhow::{Context, Result};
use benilla_dbc::{FieldType, Schema, SchemaField};

use crate::dbc::{loc_str, parse, u32_at};
use crate::Chain;

/// One `WMOAreaTable` row's audio fields, `0` for none or the whole-WMO row's.
#[derive(Clone)]
pub struct WmoArea {
    /// The row id, the client's indoor dedup key (`[0x86860c]`): while it stays the same, the
    /// zone-text update is skipped.
    pub id: u32,
    /// `SoundProviderPreferences` ids, `[dry, underwater]`.
    pub sound_provider: [u32; 2],
    /// `SoundAmbience.dbc` id.
    pub ambience: u32,
    /// `ZoneMusic.dbc` id.
    pub zone_music: u32,
    /// `ZoneIntroMusicTable.dbc` id, the entry fanfare.
    pub intro_sound: u32,
    /// The `AreaTable.dbc` area the building counts as (0 = none). The area query `0x6703a0` reads
    /// the whole-WMO row's (`0x670429`, `0x670437`): Ironforge reports its own area.
    pub area_table_id: u32,
    /// The interior's display name in the locale's column, empty for an unnamed row.
    pub name: String,
}

/// The sound fields an indoor player's area update applies (`0x67e670`), 0 for none.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct WmoAreaSound {
    /// `SoundProviderPreferences` ids, `[dry, underwater]`.
    pub sound_provider: [u32; 2],
    pub ambience: u32,
    pub zone_music: u32,
    pub intro_sound: u32,
}

impl WmoAreaSound {
    /// Each field from the group's row, or from the whole-WMO row where the group's is 0
    /// (`0x67e723`-`0x67e7c1`). A −1 stops at the group's row and names nothing. Without a group
    /// row the whole-WMO row is never looked up (`0x69d9ce`), and every field is 0.
    pub fn of(group: Option<&WmoArea>, whole: Option<&WmoArea>) -> Self {
        let Some(group) = group else {
            return Self::default();
        };
        let field = |of: fn(&WmoArea) -> u32| {
            let id = match of(group) {
                0 => whole.map_or(0, of),
                id => id,
            };
            if id == u32::MAX {
                0
            } else {
                id
            }
        };
        Self {
            sound_provider: [
                field(|r| r.sound_provider[0]),
                field(|r| r.sound_provider[1]),
            ],
            ambience: field(|r| r.ambience),
            zone_music: field(|r| r.zone_music),
            intro_sound: field(|r| r.intro_sound),
        }
    }
}

/// The table keyed for the runtime lookup: exact group rows and whole-WMO defaults.
pub struct WmoAreaCatalog {
    /// `(WMOID, NameSetID, WMOGroupID)` to its group row.
    groups: HashMap<(u32, u32, u32), WmoArea>,
    /// `(WMOID, NameSetID)` to the `WMOGroupID == −1` whole-WMO row.
    defaults: HashMap<(u32, u32), WmoArea>,
}

impl WmoAreaCatalog {
    /// A catalog of `(WMOID, NameSetID, WMOGroupID, row)` rows, `u32::MAX` the whole-WMO row, for
    /// tests that run without an install.
    pub fn from_rows(rows: impl IntoIterator<Item = (u32, u32, u32, WmoArea)>) -> Self {
        let (mut groups, mut defaults) = (HashMap::new(), HashMap::new());
        for (wmo_id, name_set, group, area) in rows {
            if group == u32::MAX {
                defaults.insert((wmo_id, name_set), area);
            } else {
                groups.insert((wmo_id, name_set, group), area);
            }
        }
        Self { groups, defaults }
    }

    /// The hit group's own row by exact key, the zone-text chain's second query (`0x69d8f0`, one
    /// bsearch at `0x7ccd30` with no name-set retry, default fallback or overlay): its name, if
    /// any, refills the subzone slot.
    pub fn group_row(&self, wmo_id: u32, name_set: u32, group_id: u32) -> Option<&WmoArea> {
        self.groups.get(&(wmo_id, name_set, group_id))
    }

    /// The whole-WMO row by exact key, the zone-text chain's first query (`0x69d830` to
    /// `0x7ccde0`, `push 0xffffffff`): a name unlike the subzone overrides the zone slot, an
    /// unnamed row falls back to an `AreaTable` name, and a missing row never overrides.
    pub fn default_row(&self, wmo_id: u32, name_set: u32) -> Option<&WmoArea> {
        self.defaults.get(&(wmo_id, name_set))
    }

    pub fn len(&self) -> usize {
        self.groups.len() + self.defaults.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn schema() -> Schema {
    let mut s = Schema::new("WMOAreaTable");
    for name in [
        "ID",
        "WMOID",
        "NameSetID",
        "WMOGroupID",
        "SoundProviderPref",
        "SoundProviderPrefUnderwater",
        "AmbienceID",
        "ZoneMusic",
        "IntroSound",
        "Flags",
        "AreaTableID",
    ] {
        s.add_field(SchemaField::new(name, FieldType::UInt32));
    }
    s.add_field(SchemaField::new("AreaName", FieldType::String));
    for i in 12..20 {
        s.add_field(SchemaField::new(format!("_pad{i}"), FieldType::UInt32));
    }
    s
}

/// Read `WMOAreaTable.dbc` off the patch chain.
pub fn load_wmo_area_catalog(chain: &mut Chain) -> Result<WmoAreaCatalog> {
    let bytes = chain
        .read_file("DBFilesClient\\WMOAreaTable.dbc")
        .context("reading WMOAreaTable.dbc")?;
    let rs = parse(&bytes, schema(), "WMOAreaTable")?;
    let locale = chain.locale();
    let mut groups = HashMap::new();
    let mut defaults = HashMap::new();
    for r in rs.records() {
        let wmo_id = u32_at(r, 1).unwrap_or(0);
        let name_set = u32_at(r, 2).unwrap_or(0);
        let group = u32_at(r, 3).unwrap_or(0);
        let area = WmoArea {
            id: u32_at(r, 0).unwrap_or(0),
            sound_provider: [u32_at(r, 4).unwrap_or(0), u32_at(r, 5).unwrap_or(0)],
            ambience: u32_at(r, 6).unwrap_or(0),
            zone_music: u32_at(r, 7).unwrap_or(0),
            intro_sound: u32_at(r, 8).unwrap_or(0),
            area_table_id: u32_at(r, 10).unwrap_or(0),
            name: loc_str(&rs, r, 11, locale).unwrap_or_default(),
        };
        if group == u32::MAX {
            defaults.insert((wmo_id, name_set), area);
        } else {
            groups.insert((wmo_id, name_set, group), area);
        }
    }
    Ok(WmoAreaCatalog { groups, defaults })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_wmo_area_resolves_abbey_and_chapel() {
        let data = crate::wow_data_or_skip!();
        let mut chain = crate::open_chain(&data).expect("open chain");
        let cat = load_wmo_area_catalog(&mut chain).expect("load WMOAreaTable");
        // 21115 rows but 21105 distinct (wmo, nameset, group) keys: the shipped data repeats 10.
        assert_eq!(cat.len(), 21105, "all distinct rows load");

        // The abbey (59): the near-empty "Main Hall" takes the whole-WMO row's sound, the chant.
        let sound = |wmo, set, group| {
            WmoAreaSound::of(cat.group_row(wmo, set, group), cat.default_row(wmo, set))
        };
        let hall = sound(59, 0, 1934);
        assert_eq!(hall.intro_sound, 221, "the chant reaches the hall");
        assert_eq!((hall.zone_music, hall.ambience), (204, 26));
        assert_eq!(sound(59, 0, 9999), WmoAreaSound::default(), "no group row");

        // Northshire's own placement is name set 1, whose whole-WMO row names its area.
        assert_eq!(cat.default_row(59, 1).unwrap().area_table_id, 24);
        assert_eq!(cat.default_row(59, 0).unwrap().area_table_id, 0);

        // Chapel (656) group 478: cave reverb and ambience over the whole-WMO underwater preset,
        // and no music on either row.
        let chapel = sound(656, 0, 478);
        assert_eq!(chapel.sound_provider, [75, 11]);
        assert_eq!((chapel.ambience, chapel.zone_music), (50, 0));

        // A named row reads through the locale's column.
        let inn = cat.default_row(53, 2).or_else(|| cat.default_row(53, 0));
        assert!(inn.is_some(), "the Goldshire inn WMO has rows");
    }

    fn row(provider: [u32; 2], ambience: u32, zone_music: u32, intro_sound: u32) -> WmoArea {
        WmoArea {
            id: 1,
            sound_provider: provider,
            ambience,
            zone_music,
            intro_sound,
            area_table_id: 0,
            name: String::new(),
        }
    }

    /// `0x67e723`-`0x67e7c1` and the early return of `0x69d9ce`.
    #[test]
    fn a_room_takes_its_sound_from_its_row_then_the_building_s() {
        let whole = row([75, 11], 26, 204, 221);
        let room = row([0, 12], 50, 0, u32::MAX);
        assert_eq!(
            WmoAreaSound::of(Some(&room), Some(&whole)),
            WmoAreaSound {
                sound_provider: [75, 12],
                ambience: 50,
                zone_music: 204,
                intro_sound: 0,
            },
        );
        let silent = row([0; 2], 0, 0, 0);
        assert_eq!(
            WmoAreaSound::of(Some(&silent), None),
            WmoAreaSound::default()
        );
        assert_eq!(
            WmoAreaSound::of(None, Some(&whole)),
            WmoAreaSound::default()
        );
    }
}
