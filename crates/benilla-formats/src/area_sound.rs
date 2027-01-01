//! The zone audio tables: `AreaTable` (the row an MCNK `areaId` names) joined to `ZoneMusic`,
//! `SoundAmbience` and `ZoneIntroMusicTable`. `AreaTable.dbc` has 25 columns in 5875, not the 28
//! of later builds: the eleven `area_schema` names, `AreaName_lang` (11-19), `FactionGroupMask`
//! and `LiquidTypeID[4]`.

use std::collections::HashMap;

use crate::Chain;
use anyhow::{Context, Result};
use benilla_dbc::{FieldType, Schema, SchemaField};

use crate::dbc::{loc_str, parse, str_at, u32_at};

/// The audio-relevant slice of one `AreaTable` row.
pub struct AreaEntry {
    pub id: u32,
    /// The parent zone, `0` for a top-level one; a subzone inherits its unset audio ids.
    pub parent: u32,
    /// `SoundAmbience.dbc` id, `0` to inherit.
    pub ambience: u32,
    /// `ZoneMusic.dbc` id, `0` to inherit.
    pub zone_music: u32,
    /// `ZoneIntroMusicTable.dbc` id, `0` to inherit.
    pub intro_sound: u32,
    /// `SoundProviderPreferences.dbc` id of the dry-land reverb preset, `0` to inherit;
    /// interiors carry theirs on `WMOAreaTable`.
    pub sound_provider: u32,
    /// The preset while the listener is submerged (11 is "Underwater"), `0` to inherit.
    pub sound_provider_underwater: u32,
    /// The zone/subzone display name, the locale's column.
    pub name: String,
}

/// One `ZoneMusic` row. All `[2]` arrays are `[day, night]`.
pub struct ZoneMusicEntry {
    pub id: u32,
    pub set_name: String,
    /// The bounds of the silence between tracks, ms; the client takes one fixed point between
    /// them (`0x460100`).
    pub silence_min: [u32; 2],
    pub silence_max: [u32; 2],
    /// `SoundEntries` kits (type 28), the track pool per phase.
    pub sounds: [u32; 2],
}

/// One `ZoneIntroMusicTable` row, the fanfare on entering an area.
pub struct ZoneIntroEntry {
    pub id: u32,
    pub sound_id: u32,
    /// Higher wins when nested areas compete.
    pub priority: u32,
    /// Replay throttle in minutes.
    pub min_delay_minutes: u32,
}

/// One `SoundAmbience` row: the looping ambience kits (type 50), `[day, night]`.
pub struct SoundAmbienceEntry {
    pub id: u32,
    pub kits: [u32; 2],
}

/// The `SetName` of the row a ghost hears (`0x836404`).
const GHOST_MUSIC: &str = "GhostMusic (DONOTRENAME)";

/// The four tables, resolvable from an MCNK `areaId`.
pub struct AreaSoundCatalog {
    areas: HashMap<u32, AreaEntry>,
    zone_music: HashMap<u32, ZoneMusicEntry>,
    ghost_music: u32,
    intros: HashMap<u32, ZoneIntroEntry>,
    ambience: HashMap<u32, SoundAmbienceEntry>,
}

/// An area's audio after the parent walk.
pub struct AreaAudio<'a> {
    pub area_name: &'a str,
    pub music: Option<&'a ZoneMusicEntry>,
    pub intro: Option<&'a ZoneIntroEntry>,
    pub ambience: Option<&'a SoundAmbienceEntry>,
    /// Resolved `SoundProviderPreferences` ids, `[dry, underwater]` (0 = none up the chain).
    pub sound_provider: [u32; 2],
}

impl AreaSoundCatalog {
    /// A catalog holding one `ZoneMusic` row of no tracks, `[day, night]` silence bounds, for
    /// consumers' unit tests.
    pub fn zone_music_for_tests(id: u32, silence_min: [u32; 2], silence_max: [u32; 2]) -> Self {
        let row = ZoneMusicEntry {
            id,
            set_name: String::new(),
            silence_min,
            silence_max,
            sounds: [0; 2],
        };
        Self {
            areas: HashMap::new(),
            zone_music: HashMap::from([(id, row)]),
            ghost_music: 0,
            intros: HashMap::new(),
            ambience: HashMap::new(),
        }
    }

    pub fn area(&self, id: u32) -> Option<&AreaEntry> {
        self.areas.get(&id)
    }

    pub fn zone_music(&self, id: u32) -> Option<&ZoneMusicEntry> {
        self.zone_music.get(&id)
    }

    /// The id of the row a ghost hears, found by its exact name (`0x45ffc0`, `0x460012`); 0 when
    /// the table has none.
    pub fn ghost_music(&self) -> u32 {
        self.ghost_music
    }

    /// An indoor player's audio rows, the building's alone: a field it leaves at 0 is silence, never
    /// the terrain area's (`0x67e5c4` takes `0x67e670` and not `0x67e7f0`).
    pub fn indoor(&self, sound: &crate::WmoAreaSound) -> AreaAudio<'_> {
        AreaAudio {
            area_name: "",
            music: self.zone_music.get(&sound.zone_music),
            intro: self.intros.get(&sound.intro_sound),
            ambience: self.ambience.get(&sound.ambience),
            sound_provider: sound.sound_provider,
        }
    }

    /// An `areaId`'s audio rows, each id left `0` taken from the nearest ancestor up
    /// `ParentAreaID`: a subzone without its own music plays its zone's.
    pub fn resolve(&self, area_id: u32) -> Option<AreaAudio<'_>> {
        let first = self.areas.get(&area_id)?;
        let (mut music, mut intro, mut ambience) = (None, None, None);
        let mut provider = [0u32; 2];
        let mut cur = Some(first);
        for _ in 0..8 {
            let Some(a) = cur else { break };
            if music.is_none() && a.zone_music != 0 {
                music = self.zone_music.get(&a.zone_music);
            }
            if intro.is_none() && a.intro_sound != 0 {
                intro = self.intros.get(&a.intro_sound);
            }
            if ambience.is_none() && a.ambience != 0 {
                ambience = self.ambience.get(&a.ambience);
            }
            if provider[0] == 0 {
                provider[0] = a.sound_provider;
            }
            if provider[1] == 0 {
                provider[1] = a.sound_provider_underwater;
            }
            if a.parent == 0 {
                break;
            }
            cur = self.areas.get(&a.parent);
        }
        Some(AreaAudio {
            area_name: &first.name,
            music,
            intro,
            ambience,
            sound_provider: provider,
        })
    }

    pub fn len(&self) -> usize {
        self.areas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }
}

fn area_schema() -> Schema {
    let mut s = Schema::new("AreaTable");
    for (i, name) in [
        "ID",
        "ContinentID",
        "ParentAreaID",
        "AreaBit",
        "Flags",
        "SoundProviderPref",
        "SoundProviderPrefUnderwater",
        "AmbienceID",
        "ZoneMusic",
        "IntroSound",
        "ExplorationLevel",
    ]
    .into_iter()
    .enumerate()
    {
        debug_assert!(i < 11);
        s.add_field(SchemaField::new(name, FieldType::UInt32));
    }
    s.add_field(SchemaField::new("AreaName", FieldType::String));
    for i in 12..25 {
        s.add_field(SchemaField::new(format!("_pad{i}"), FieldType::UInt32));
    }
    s
}

fn zone_music_schema() -> Schema {
    let mut s = Schema::new("ZoneMusic");
    s.add_field(SchemaField::new("ID", FieldType::UInt32));
    s.add_field(SchemaField::new("SetName", FieldType::String));
    for name in [
        "SilenceMinDay",
        "SilenceMinNight",
        "SilenceMaxDay",
        "SilenceMaxNight",
        "SoundDay",
        "SoundNight",
    ] {
        s.add_field(SchemaField::new(name, FieldType::UInt32));
    }
    s
}

fn intro_schema() -> Schema {
    let mut s = Schema::new("ZoneIntroMusicTable");
    s.add_field(SchemaField::new("ID", FieldType::UInt32));
    s.add_field(SchemaField::new("Name", FieldType::String));
    s.add_field(SchemaField::new("SoundID", FieldType::UInt32));
    s.add_field(SchemaField::new("Priority", FieldType::UInt32));
    s.add_field(SchemaField::new("MinDelayMinutes", FieldType::UInt32));
    s
}

fn ambience_schema() -> Schema {
    let mut s = Schema::new("SoundAmbience");
    s.add_field(SchemaField::new("ID", FieldType::UInt32));
    s.add_field(SchemaField::new("AmbienceDay", FieldType::UInt32));
    s.add_field(SchemaField::new("AmbienceNight", FieldType::UInt32));
    s
}

/// Read the four tables off the patch chain.
pub fn load_area_sound_catalog(chain: &mut Chain) -> Result<AreaSoundCatalog> {
    let locale = chain.locale();
    let read = |chain: &mut Chain, file: &str, schema: Schema, what: &str| {
        let bytes = chain
            .read_file(file)
            .with_context(|| format!("reading {file}"))?;
        parse(&bytes, schema, what)
    };

    let rs = read(
        chain,
        "DBFilesClient\\AreaTable.dbc",
        area_schema(),
        "AreaTable",
    )?;
    let mut areas = HashMap::with_capacity(rs.records().len());
    for r in rs.records() {
        let Some(id) = u32_at(r, 0) else { continue };
        areas.insert(
            id,
            AreaEntry {
                id,
                parent: u32_at(r, 2).unwrap_or(0),
                ambience: u32_at(r, 7).unwrap_or(0),
                zone_music: u32_at(r, 8).unwrap_or(0),
                intro_sound: u32_at(r, 9).unwrap_or(0),
                sound_provider: u32_at(r, 5).unwrap_or(0),
                sound_provider_underwater: u32_at(r, 6).unwrap_or(0),
                name: loc_str(&rs, r, 11, locale).unwrap_or_default(),
            },
        );
    }

    let rs = read(
        chain,
        "DBFilesClient\\ZoneMusic.dbc",
        zone_music_schema(),
        "ZoneMusic",
    )?;
    let mut zone_music = HashMap::with_capacity(rs.records().len());
    let mut ghost_music = 0;
    for r in rs.records() {
        let Some(id) = u32_at(r, 0) else { continue };
        if ghost_music == 0 && str_at(&rs, r, 1).is_some_and(|n| n == GHOST_MUSIC) {
            ghost_music = id;
        }
        zone_music.insert(
            id,
            ZoneMusicEntry {
                id,
                set_name: str_at(&rs, r, 1).unwrap_or_default(),
                silence_min: [u32_at(r, 2).unwrap_or(0), u32_at(r, 3).unwrap_or(0)],
                silence_max: [u32_at(r, 4).unwrap_or(0), u32_at(r, 5).unwrap_or(0)],
                sounds: [u32_at(r, 6).unwrap_or(0), u32_at(r, 7).unwrap_or(0)],
            },
        );
    }

    let rs = read(
        chain,
        "DBFilesClient\\ZoneIntroMusicTable.dbc",
        intro_schema(),
        "ZoneIntroMusicTable",
    )?;
    let mut intros = HashMap::with_capacity(rs.records().len());
    for r in rs.records() {
        let Some(id) = u32_at(r, 0) else { continue };
        intros.insert(
            id,
            ZoneIntroEntry {
                id,
                sound_id: u32_at(r, 2).unwrap_or(0),
                priority: u32_at(r, 3).unwrap_or(0),
                min_delay_minutes: u32_at(r, 4).unwrap_or(0),
            },
        );
    }

    let rs = read(
        chain,
        "DBFilesClient\\SoundAmbience.dbc",
        ambience_schema(),
        "SoundAmbience",
    )?;
    let mut ambience = HashMap::with_capacity(rs.records().len());
    for r in rs.records() {
        let Some(id) = u32_at(r, 0) else { continue };
        ambience.insert(
            id,
            SoundAmbienceEntry {
                id,
                kits: [u32_at(r, 1).unwrap_or(0), u32_at(r, 2).unwrap_or(0)],
            },
        );
    }

    Ok(AreaSoundCatalog {
        areas,
        zone_music,
        ghost_music,
        intros,
        ambience,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 5875 tables: Elwynn Forest (area 12) and a subzone inheriting its music.
    #[test]
    fn real_area_chain_resolves_elwynn() {
        let data = crate::wow_data_or_skip!();
        let mut chain = crate::open_chain(&data).expect("open chain");
        let cat = load_area_sound_catalog(&mut chain).expect("load area-sound catalog");
        assert_eq!(cat.len(), 1081, "all AreaTable rows load");

        let elwynn = cat.resolve(12).expect("Elwynn resolves");
        assert_eq!(elwynn.area_name, "Elwynn Forest");
        assert_eq!(
            elwynn.sound_provider,
            [0, 11],
            "Elwynn: no dry reverb, Underwater preset submerged"
        );
        assert_eq!(
            cat.resolve(24).expect("Northshire Abbey").sound_provider,
            [73, 11],
            "the abbey carries PRESET_AUDITORIUM dry"
        );
        let ghost = cat.zone_music(cat.ghost_music()).expect("the ghost row");
        assert_eq!((ghost.id, ghost.sounds), (36, [3820, 3821]));

        let music = elwynn.music.expect("Elwynn has zone music");
        assert_eq!(music.set_name, "Zone-Forest");
        assert_eq!(music.silence_min, [180_000, 180_000]);
        assert_eq!(music.silence_max, [300_000, 300_000]);
        assert_eq!(music.sounds, [2523, 2523]);
        assert!(elwynn.ambience.is_some(), "Elwynn has ambience");

        let sub = cat
            .areas
            .values()
            .find(|a| a.parent == 12 && a.zone_music == 0)
            .expect("some Elwynn subzone without its own music");
        let resolved = cat.resolve(sub.id).expect("subzone resolves");
        assert_eq!(
            resolved.music.expect("inherited music").id,
            music.id,
            "subzone {} ({}) inherits Elwynn's music",
            sub.id,
            sub.name
        );
    }
}
