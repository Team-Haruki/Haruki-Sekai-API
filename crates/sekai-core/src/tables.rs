//! Master table names with a meaning shared across roles.

/// Tables consumers cannot work without; never pruned whatever the dump says.
/// deck-service's required keys (`deck-service/src/registry.rs`), which include
/// the event tracker's `events` and `worldBlooms`, plus Haruki-Cloud's card and
/// gacha lookups.
pub const BUILTIN_PROTECTED_TABLES: &[&str] = &[
    "areaItemLevels",
    "areaItems",
    "areas",
    "cardEpisodes",
    "cards",
    "cardRarities",
    "characterRanks",
    "eventCards",
    "eventDeckBonuses",
    "eventExchangeSummaries",
    "events",
    "eventItems",
    "eventRarityBonusRates",
    "gameCharacters",
    "gameCharacterUnits",
    "honors",
    "masterLessons",
    "musicDifficulties",
    "musics",
    "musicVocals",
    "shopItems",
    "skills",
    "worldBloomDifferentAttributeBonuses",
    "worldBlooms",
    "worldBloomSupportDeckBonuses",
    "cardSupplies",
    "gachas",
];
