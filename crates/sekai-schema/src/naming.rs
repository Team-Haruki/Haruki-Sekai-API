//! Table names: the one pluralisation rule, used in both directions.
//!
//! * Generator: a model's lowercased type alias (`Cardraritie`, `Omikuji`,
//!   `Box`, `StreamingLiveCategory`) is the singular; [`pluralize`] gives its
//!   table (`cardrarities`, `omikujis`, `boxes`, `streaminglivecategories`).
//! * Ingest: a master file stem (`cardRarities`, `omikuji`) is normalized with
//!   [`normalize_stem`] and looked up with [`stem_candidates`] among the keys
//!   every table registers ([`table_lookup_keys`]).
//!
//! Both directions build names from the same [`PluralForm`]s, so a table the
//! generator names from an alias is always reached by that alias as a stem
//! (and, of course, by the table name itself). Changing anything here renames
//! tables or rebinds files to other tables: the generator's drift check and
//! the ingest's stem tests fail first.

/// Endings that take `es` (`box` -> `boxes`).
const SIBILANT_ENDINGS: [&str; 5] = ["ch", "sh", "ss", "x", "z"];
/// `y` endings that keep the `y` (`day` -> `days`, not `daies`).
const VOWEL_Y_ENDINGS: [&str; 4] = ["ay", "ey", "oy", "uy"];

/// One way of turning a singular into a plural.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluralForm {
    /// The word already ends in `s` (`cards`, `musicartists`): kept as is.
    Same,
    /// `+s` (`omikuji` -> `omikujis`, `cardraritie` -> `cardrarities`).
    S,
    /// `+es` (`box` -> `boxes`).
    Es,
    /// `y` -> `ies` (`category` -> `categories`); only for a `y` ending.
    Ies,
}

impl PluralForm {
    /// The forms the ingest tries on a file stem, in this order.
    pub const LOOKUP_ORDER: [PluralForm; 4] = [
        PluralForm::Same,
        PluralForm::S,
        PluralForm::Es,
        PluralForm::Ies,
    ];

    /// `word` in this form; `None` when the form does not apply (`Ies` on a
    /// word without a `y` ending).
    pub fn apply(self, word: &str) -> Option<String> {
        match self {
            PluralForm::Same => Some(word.to_string()),
            PluralForm::S => Some(format!("{word}s")),
            PluralForm::Es => Some(format!("{word}es")),
            PluralForm::Ies => word.strip_suffix('y').map(|stem| format!("{stem}ies")),
        }
    }
}

/// The form [`pluralize`] gives `singular` (lowercase ASCII).
pub fn plural_form(singular: &str) -> PluralForm {
    if singular.ends_with('s') {
        PluralForm::Same
    } else if SIBILANT_ENDINGS
        .iter()
        .any(|ending| singular.ends_with(ending))
    {
        PluralForm::Es
    } else if singular.ends_with('y')
        && !VOWEL_Y_ENDINGS
            .iter()
            .any(|ending| singular.ends_with(ending))
    {
        PluralForm::Ies
    } else {
        PluralForm::S
    }
}

/// Table name of a model whose lowercased type alias is `singular`.
pub fn pluralize(singular: &str) -> String {
    plural_form(singular)
        .apply(singular)
        .expect("plural_form only picks Ies for a y ending")
}

/// The key a master file stem is looked up with: lowercase, no underscores
/// (`cardRarities` -> `cardrarities`, `card_rarities` -> `cardrarities`).
pub fn normalize_stem(stem: &str) -> String {
    stem.to_lowercase().replace('_', "")
}

/// Keys `table` registers for the stem lookup, in registration order: its
/// name without underscores and, for a name ending in `s`, the singular that
/// [`PluralForm::S`] (or [`PluralForm::Same`]) made it from.
pub fn table_lookup_keys(table: &str) -> Vec<String> {
    let mut keys = vec![table.replace('_', "")];
    if let Some(singular) = table.strip_suffix('s') {
        keys.push(singular.replace('_', ""));
    }
    keys
}

/// Keys tried for a normalized stem, in order (first hit wins): the stem
/// itself, then every plural form of it ([`PluralForm::LOOKUP_ORDER`]).
pub fn stem_candidates(normalized: &str) -> Vec<String> {
    PluralForm::LOOKUP_ORDER
        .iter()
        .filter_map(|form| form.apply(normalized))
        .collect()
}

/// Table a master file stem maps to, given the lookup built from
/// [`table_lookup_keys`] (later tables overwrite earlier ones on a shared
/// key; the generator refuses such collisions).
pub fn resolve_stem<'a>(stem: &str, lookup: impl Fn(&str) -> Option<&'a str>) -> Option<&'a str> {
    stem_candidates(&normalize_stem(stem))
        .iter()
        .find_map(|key| lookup(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn pluralizes_aliases_like_the_generated_tables() {
        for (singular, plural) in [
            ("omikuji", "omikujis"),
            ("musiccategorie", "musiccategories"),
            ("streaminglivecategory", "streaminglivecategories"),
            ("cards", "cards"),
            ("musicartists", "musicartists"),
            ("box", "boxes"),
            ("match", "matches"),
            ("wish", "wishes"),
            ("buzz", "buzzes"),
            ("day", "days"),
            ("key", "keys"),
            ("toy", "toys"),
            ("guy", "guys"),
            ("cardcostume3d", "cardcostume3ds"),
            ("charactermissionv2", "charactermissionv2s"),
        ] {
            assert_eq!(pluralize(singular), plural, "{singular}");
        }
    }

    #[test]
    fn candidates_follow_the_lookup_order() {
        assert_eq!(
            stem_candidates("category"),
            ["category", "categorys", "categoryes", "categories"]
        );
        assert_eq!(stem_candidates("box"), ["box", "boxs", "boxes"]);
        assert_eq!(normalize_stem("Card_Rarities"), "cardrarities");
        assert_eq!(
            table_lookup_keys("music_artists"),
            ["musicartists", "musicartist"]
        );
        assert_eq!(table_lookup_keys("boxes"), ["boxes", "boxe"]);
        assert_eq!(table_lookup_keys("ngword"), ["ngword"]);
    }

    /// Every alias reaches the table pluralize names for it, and so does the
    /// table name, through the ingest lookup.
    #[test]
    fn a_generated_table_is_reached_from_its_alias_and_its_name() {
        let aliases = [
            "omikuji",
            "musiccategorie",
            "streaminglivecategory",
            "cards",
            "box",
            "day",
            "cardcostume3d",
            "match",
        ];
        let mut lookup: HashMap<String, String> = HashMap::new();
        for alias in aliases {
            let table = pluralize(alias);
            for key in table_lookup_keys(&table) {
                lookup.insert(key, table.clone());
            }
        }
        for alias in aliases {
            let table = pluralize(alias);
            let resolve = |stem: &str| resolve_stem(stem, |k| lookup.get(k).map(String::as_str));
            assert_eq!(resolve(alias), Some(table.as_str()), "{alias}");
            assert_eq!(resolve(&table), Some(table.as_str()), "{table}");
        }
        assert_eq!(
            resolve_stem("unknownThing", |k| lookup.get(k).map(String::as_str)),
            None
        );
    }
}
