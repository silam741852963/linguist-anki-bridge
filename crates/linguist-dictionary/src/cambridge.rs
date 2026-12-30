//! Cambridge Dictionary entry pages (`cambridge-html-v1`) as inert evidence.
//!
//! American English first: the American dictionary block (`cacd`) supplies the
//! entries, senses, US IPA and US audio. The British learner's block (`cald4`)
//! adds the senses the American one lacks (up to three per part of speech,
//! each its own entry; a reworded sense is left out), and every other block
//! adds word-level extras by part of speech: synonyms, related words, SMART
//! Vocabulary and illustrations. Page text is read with fixed selectors;
//! links and scripts are never followed.
use crate::{DictionaryPage, Error};
use linguist_core::{DictionaryEntry, Example, Language, Provenance, Sense, canonical};
use scraper::{ElementRef, Html, Selector};
use std::collections::BTreeMap;

pub const PROVIDER: &str = "cambridge-html-v1";
pub const ORIGIN: &str = "https://dictionary.cambridge.org";
pub const PAGE: &str = "https://dictionary.cambridge.org/dictionary/english/";
/// Cambridge's own search: it redirects a phrase to the entry that holds it
/// (`palm something off` to `palm-off`, `be (all) the rage` to
/// `be-all-the-rage`), and an unknown one to its spelling suggestions.
pub const SEARCH: &str = "https://dictionary.cambridge.org/search/direct/";
/// A word's entry, a phrasal verb's (`go back on something`) and an idiom's
/// (`be pressed for time`, which has no word entry around it).
const ENTRY: &str = ".entry-body__el, .pr.idiom-block";
/// Bounds on word-level extras kept per entry.
const MAX_WORDS: usize = 24;

fn select(css: &str) -> Selector {
    Selector::parse(css).expect("static selector")
}
/// Control characters dropped too: Anki removes them on save, so a field
/// holding one never reads back as written (WP-24 2303: a DEL in Cambridge's
/// example "the blood platelets will agglutinate rapidly").
fn text(node: ElementRef) -> String {
    node.text()
        .collect::<String>()
        .replace(|c: char| c.is_control(), " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
/// A definition's own words: its register labels ("infml disapproving")
/// sit inside it and would run into the first word.
fn definition_text(node: ElementRef) -> String {
    node.descendants()
        .filter_map(|n| n.value().as_text().map(|t| (n, t)))
        .filter(|(n, _)| {
            !n.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| e.classes().any(|c| c == "lab"))
            })
        })
        .map(|(_, t)| t.to_string())
        .collect::<String>()
        .replace(|c: char| c.is_control(), " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn first(node: ElementRef, css: &str) -> Option<String> {
    node.select(&select(css))
        .next()
        .map(text)
        .filter(|t| !t.is_empty())
}
/// An example a learner can read as one sentence: Cambridge also gives
/// patterns with alternatives ("high/low esteem") and examples glossed in
/// brackets ("(= We respected them a lot/very little)"), which a card would
/// show as its own sentence (WP-24 3963).
fn learner_sentence(example: &str) -> bool {
    let chars: Vec<char> = example.chars().collect();
    let alternatives = chars
        .windows(3)
        .any(|w| w[1] == '/' && w[0].is_alphabetic() && w[2].is_alphabetic());
    !alternatives && !example.contains("(=")
}
fn all(node: ElementRef, css: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in node.select(&select(css)).map(text) {
        if !value.is_empty() && !out.contains(&value) {
            out.push(value);
        }
    }
    out
}
/// A word's part of speech, or a phrase's ("phrasal verb", "idiom").
fn part_of_speech(entry: ElementRef) -> String {
    first(entry, ".posgram .pos")
        .or_else(|| first(entry, ".pos-header .pos, .di-info .pos"))
        .unwrap_or_default()
}
fn absolute(path: &str) -> Option<String> {
    let path = path.trim();
    if path.starts_with('/') && !path.starts_with("//") {
        Some(format!(
            "{ORIGIN}{}",
            path.split('?').next().unwrap_or(path)
        ))
    } else {
        None
    }
}

/// Word-level extras of one part of speech, from any dictionary block.
#[derive(Default)]
struct Extras {
    synonyms: Vec<String>,
    related: Vec<String>,
    smart_topic: Vec<String>,
    smart_words: Vec<String>,
    images: Vec<String>,
    ipa_us: Vec<String>,
    ipa_uk: Vec<String>,
    audio_us: Vec<String>,
    /// WP-27: the CEFR level of each definition any block marks (the
    /// learner's dictionary does, the American one does not).
    levels: Vec<(String, String)>,
    /// WP-25: the irregular inflections the header lists (went, gone,
    /// supernovae), for the harvester's lemmatizer.
    irregular: Vec<String>,
}
const CEFR: [&str; 6] = ["A1", "A2", "B1", "B2", "C1", "C2"];
/// Senses another block may add to one part of speech the primary block
/// covers, so the Meaning stays a short list.
const MAX_EXTRA_SENSES: usize = 3;

/// Words that carry no meaning of their own in a definition.
const DEFINITION_STOPWORDS: [&str; 54] = [
    "a",
    "an",
    "the",
    "of",
    "or",
    "and",
    "to",
    "in",
    "on",
    "for",
    "with",
    "that",
    "which",
    "is",
    "are",
    "be",
    "been",
    "used",
    "from",
    "its",
    "it",
    "at",
    "by",
    "as",
    "not",
    "can",
    "where",
    "when",
    "like",
    "also",
    "something",
    "someone",
    "very",
    "often",
    "usually",
    "especially",
    "esp",
    "this",
    "who",
    "has",
    "have",
    "their",
    "your",
    "one",
    "about",
    "they",
    "them",
    "you",
    "those",
    "these",
    "was",
    "were",
    "what",
    "some",
];

/// The meaning-bearing words of a definition, cut to four letters so that
/// store and storing, or elephant and elephant's, count as one word.
fn definition_words(definition: &str) -> Vec<String> {
    let mut words: Vec<String> = definition
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 1 && !DEFINITION_STOPWORDS.contains(w))
        .map(|w| w.chars().take(4).collect())
        .collect();
    words.sort();
    words.dedup();
    words
}

/// True when `other` (another block's definition) says what `primary`
/// already says, in other words: more than half of the shorter one's
/// meaning-bearing words are in both. The American and British blocks word
/// one sense differently ("an elephant's nose, which is like a long tube"
/// and "the long, tube-shaped nose of an elephant"), and one may add a
/// clause the other lacks ("..., often when travelling or going to live in
/// a new place").
fn same_sense(primary: &str, other: &str) -> bool {
    let theirs = definition_words(other);
    let ours = definition_words(primary);
    let shorter = theirs.len().min(ours.len());
    if shorter == 0 {
        return true;
    }
    let shared = theirs.iter().filter(|w| ours.contains(w)).count();
    shared * 2 > shorter
}
fn merge(into: &mut Vec<String>, values: Vec<String>) {
    for value in values {
        if !into.contains(&value) && into.len() < MAX_WORDS {
            into.push(value);
        }
    }
}

pub fn request_url(query: &str) -> Result<url::Url, Error> {
    let mut url = url::Url::parse(SEARCH).map_err(|_| Error::Schema)?;
    url.query_pairs_mut()
        .append_pair("datasetsearch", "english")
        .append_pair("q", query);
    Ok(url)
}

/// Parse one entry page. A page without dictionary blocks (Cambridge
/// redirects unknown words to its home page) yields no entries.
pub fn parse_page(
    query: &str,
    target: &Language,
    bytes: &[u8],
    max_bytes: u64,
    max_entries: usize,
) -> Result<DictionaryPage, Error> {
    if max_bytes == 0 || max_entries == 0 {
        return Err(Error::InvalidLimits);
    }
    if target.as_str().split('-').next() != Some("en") {
        return Err(Error::UnsupportedLanguage);
    }
    let query = query.trim();
    if query.is_empty() || query.chars().any(char::is_control) {
        return Err(Error::InvalidQuery);
    }
    if bytes.len() as u64 > max_bytes {
        return Err(Error::BodyLimit);
    }
    let html = std::str::from_utf8(bytes).map_err(|_| Error::Schema)?;
    let document = Html::parse_document(html);
    let mut blocks: Vec<_> = document.select(&select("div.pr.dictionary")).collect();
    let id = |block: &ElementRef| block.value().attr("data-id").unwrap_or("").to_owned();
    // American dictionary first, so its IPA and audio lead every extra.
    if let Some(index) = blocks.iter().position(|block| id(block) == "cacd") {
        let american = blocks.remove(index);
        blocks.insert(0, american);
    }
    // Extras by part of speech across all blocks.
    let mut extras: BTreeMap<String, Extras> = BTreeMap::new();
    for block in &blocks {
        for entry in block.select(&select(ENTRY)) {
            let pos = part_of_speech(entry);
            let slot = extras.entry(pos.clone()).or_default();
            // A phrase's header inflects its verb alone (go back on: went).
            if !pos.contains("phrasal") && !pos.contains("idiom") {
                merge(
                    &mut slot.irregular,
                    all(entry, ".pos-header .irreg-infls .inf"),
                );
            }
            merge(&mut slot.synonyms, all(entry, ".xref.synonyms .x-h"));
            merge(&mut slot.related, all(entry, ".xref.related_word .x-h"));
            for runon in entry.select(&select(".runon")) {
                if let Some(word) = first(runon, ".runon-title .w") {
                    let pos = first(runon, ".pos")
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    merge(&mut slot.related, vec![format!("{word}{pos}")]);
                }
            }
            // One SMART Vocabulary topic per part of speech, with its own words.
            if slot.smart_topic.is_empty()
                && let Some(smart) = entry.select(&select(".smartt")).next()
            {
                merge(
                    &mut slot.smart_topic,
                    all(smart, ".daccord_lt a").into_iter().take(1).collect(),
                );
                merge(&mut slot.smart_words, all(smart, ".daccord_lb .hw"));
            }
            let images: Vec<String> = entry
                .select(&select(".dimg amp-img"))
                .filter_map(|img| img.value().attr("src"))
                .filter_map(absolute)
                .map(|src| src.replacen("/images/thumb/", "/images/full/", 1))
                .collect();
            merge(&mut slot.images, images);
            for def in entry.select(&select(".def-block")) {
                let level = def
                    .select(&select(".ddef_h .epp-xref"))
                    .map(text)
                    .find(|l| CEFR.contains(&l.as_str()));
                let definition = def
                    .select(&select(".ddef_h .def"))
                    .next()
                    .map(definition_text)
                    .map(|d| d.trim_end_matches(':').trim().to_lowercase());
                if let (Some(level), Some(definition)) = (level, definition) {
                    slot.levels.push((definition, level));
                }
            }
            // A phrasal verb's header ("phrasal verb with go") pronounces its
            // verb alone: no cue for the phrase.
            if let Some(header) = entry
                .select(&select(".pos-header"))
                .next()
                .filter(|header| header.select(&select(".anc-info-head")).next().is_none())
            {
                merge(&mut slot.ipa_us, all(header, ".us .ipa"));
                merge(&mut slot.ipa_uk, all(header, ".uk .ipa"));
                let audio: Vec<String> = header
                    .select(&select(".us source[type=\"audio/mpeg\"]"))
                    .filter_map(|s| s.value().attr("src"))
                    .filter_map(absolute)
                    .collect();
                merge(&mut slot.audio_us, audio);
            }
        }
    }
    // The primary (American) block's entries, then any part of speech only
    // another block defines (American run-ons carry no definition).
    let request = request_url(query)?;
    // The entry the search landed on, as the page names it.
    let source = document
        .select(&select("link[rel=\"canonical\"]"))
        .next()
        .and_then(|link| link.value().attr("href"))
        .filter(|href| href.starts_with(PAGE))
        .and_then(|href| url::Url::parse(href).ok())
        .unwrap_or_else(|| request.clone());
    let mut entries = Vec::new();
    let mut covered: Vec<String> = Vec::new();
    // The primary block's (headword, part of speech, definition) triples, so
    // another block's sense of a covered part of speech is kept only when it
    // says something the primary block does not.
    let mut primary: Vec<(String, String, String)> = Vec::new();
    // British-only senses kept per part of speech.
    let mut extra_senses: BTreeMap<String, usize> = BTreeMap::new();
    for (rank, block) in blocks.iter().enumerate() {
        let mut found_here: Vec<String> = Vec::new();
        for entry in block.select(&select(ENTRY)) {
            // A phrase's headword is the heading itself ("go back on something").
            let Some(headword) = first(entry, ".di-title .hw, .headword .hw")
                .or_else(|| first(entry, ".di-title .headword"))
            else {
                continue;
            };
            let pos = part_of_speech(entry);
            if rank > 0 && pos.is_empty() {
                continue;
            }
            // Another block's entry of a part of speech the primary block
            // covers adds only the senses that block lacks (trunk: the
            // British "main part of a blood vessel or nerve"), each as its
            // own entry so the Meaning lists every one.
            // Only the British learner's dictionary (`cald4`) adds senses;
            // the business block (`cbed`) rewords the same ones.
            let supplement = rank > 0 && covered.contains(&pos);
            if supplement && id(block) != "cald4" {
                continue;
            }
            if supplement
                && !primary
                    .iter()
                    .any(|(h, p, _)| *p == pos && h.eq_ignore_ascii_case(&headword))
            {
                continue;
            }
            found_here.push(pos.clone());
            let mut senses = Vec::new();
            for sense in entry.select(&select(".dsense")) {
                let guideword = first(sense, ".dsense_h .guideword").map(|g| {
                    g.trim_matches(|c| c == '(' || c == ')' || c == ' ')
                        .to_lowercase()
                });
                for def in sense.select(&select(".def-block")) {
                    let Some(definition) = def
                        .select(&select(".ddef_h .def"))
                        .next()
                        .map(definition_text)
                        .filter(|t| !t.is_empty())
                    else {
                        continue;
                    };
                    let definition = definition.trim_end_matches(':').trim().to_owned();
                    if supplement
                        && (primary.iter().any(|(h, p, d)| {
                            *p == pos
                                && h.eq_ignore_ascii_case(&headword)
                                && same_sense(d, &definition)
                        }) || extra_senses.get(&pos).copied().unwrap_or(0) >= MAX_EXTRA_SENSES)
                    {
                        continue;
                    }
                    if supplement {
                        *extra_senses.entry(pos.clone()).or_default() += 1;
                    } else if rank == 0 {
                        primary.push((headword.clone(), pos.clone(), definition.clone()));
                    }
                    let mut labels = vec![];
                    if !pos.is_empty() {
                        labels.push(pos.clone());
                    }
                    // Register labels ("informal", "disapproving") are labels.
                    for label in def.select(&select(".ddef_h .def .lab .usage")).map(text) {
                        if !label.is_empty() && !labels.contains(&label) {
                            labels.push(label);
                        }
                    }
                    // WP-27: the CEFR level Cambridge prints for the sense
                    // (B1), here or on the same definition in another block.
                    let level = def
                        .select(&select(".ddef_h .epp-xref"))
                        .map(text)
                        .find(|l| CEFR.contains(&l.as_str()))
                        .or_else(|| {
                            let wanted = definition.to_lowercase();
                            extras.get(&pos).and_then(|slot| {
                                slot.levels
                                    .iter()
                                    .find(|(d, _)| *d == wanted)
                                    .map(|(_, l)| l.clone())
                            })
                        });
                    if let Some(level) = level
                        && !labels.contains(&level)
                    {
                        labels.push(level);
                    }
                    if let Some(guideword) = &guideword {
                        labels.push(guideword.clone());
                    }
                    let examples = all(def, ".def-body .examp .eg")
                        .into_iter()
                        .filter(|sentence| learner_sentence(sentence))
                        .map(|sentence| Example {
                            sentence,
                            translation: String::new(),
                            provenance: Provenance::Dictionary,
                            evidence_ids: vec![],
                        })
                        .collect();
                    let key = canonical::digest(
                        "cambridge-sense",
                        &(id(block), &headword, &pos, &definition),
                    )
                    .map_err(|_| Error::Schema)?;
                    senses.push(Sense {
                        key,
                        definitions: vec![definition],
                        labels,
                        examples,
                    });
                }
            }
            if senses.is_empty() {
                continue;
            }
            let slot = extras.get(&pos);
            let mut metadata = BTreeMap::from([
                ("definition_language".into(), vec!["en".into()]),
                ("dictionary".into(), vec![id(block)]),
                ("part_of_speech".into(), vec![pos.clone()]),
            ]);
            if let Some(slot) = slot {
                for (key, values) in [
                    ("synonyms", &slot.synonyms),
                    ("smart_vocabulary_topic", &slot.smart_topic),
                    ("smart_vocabulary", &slot.smart_words),
                    ("images", &slot.images),
                    ("irregular_forms", &slot.irregular),
                    (
                        "cefr",
                        &slot
                            .levels
                            .iter()
                            .map(|(_, l)| l.clone())
                            .min()
                            .into_iter()
                            .collect(),
                    ),
                    ("ipa_us", &slot.ipa_us[..slot.ipa_us.len().min(1)].to_vec()),
                    ("ipa_uk", &slot.ipa_uk[..slot.ipa_uk.len().min(1)].to_vec()),
                    (
                        "audio_us",
                        &slot.audio_us[..slot.audio_us.len().min(1)].to_vec(),
                    ),
                ] {
                    if !values.is_empty() {
                        metadata.insert(key.into(), values.clone());
                    }
                }
            }
            let groups: Vec<Vec<Sense>> = if supplement {
                senses.into_iter().map(|sense| vec![sense]).collect()
            } else {
                vec![senses]
            };
            for senses in groups {
                entries.push(DictionaryEntry {
                    provider: PROVIDER.into(),
                    source_url: source.to_string(),
                    language: target.clone(),
                    forms: vec![headword.clone()],
                    readings: vec![],
                    senses,
                    metadata: metadata.clone(),
                    related_entries: slot.map(|s| s.related.clone()).unwrap_or_default(),
                });
            }
        }
        covered.extend(found_here);
    }
    // A definition the page repeats (pronoun's "a word that is used instead
    // of a noun") is one sense: two senses under one key are ambiguous, the
    // review offered neither, and the British "Someone's pronouns are…" was
    // left as the only choice (WP-24 2848). The first copy stays.
    let mut seen = std::collections::BTreeSet::new();
    for entry in &mut entries {
        entry.senses.retain(|sense| seen.insert(sense.key.clone()));
    }
    entries.retain(|entry| !entry.senses.is_empty());
    if entries.len() > max_entries {
        return Err(Error::EntryLimit);
    }
    let exact_matches = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.forms.iter().any(|f| f.eq_ignore_ascii_case(query)))
        .map(|(i, _)| i)
        .collect();
    Ok(DictionaryPage {
        query: query.into(),
        request_url: request.to_string(),
        raw_digest: canonical::asset_digest(bytes),
        raw_bytes: bytes.to_vec(),
        entries,
        exact_matches,
    })
}

/// Reads Cambridge media (US pronunciation MP3s, entry illustrations) named
/// by a parsed page. Only `dictionary.cambridge.org` is reachable.
pub struct MediaClient {
    reader: linguist_provider::Reader,
}
impl MediaClient {
    pub fn from_settings(
        settings: &linguist_config::Effective,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, linguist_provider::ReadError> {
        let reader = linguist_provider::Reader::from_settings(
            settings,
            environment,
            linguist_provider::Service::Dictionary,
            &["dictionary.cambridge.org"],
            &[],
        )?;
        Ok(Self { reader })
    }
    pub fn fetch(
        &self,
        url: &str,
        accept: &[&str],
    ) -> Result<Vec<u8>, linguist_provider::ReadError> {
        let url = url::Url::parse(url).map_err(|_| linguist_provider::ReadError::Policy)?;
        if url.origin().ascii_serialization() != ORIGIN {
            return Err(linguist_provider::ReadError::Policy);
        }
        Ok(self.reader.get(&url, accept)?.bytes)
    }
}

#[cfg(test)]
mod control_tests {
    #[test]
    fn control_characters_leave_the_text() {
        let html = scraper::Html::parse_fragment(
            "<span class=\"eg\">the blood platelets will agglutinate \u{7f}rapidly</span>",
        );
        let node = html.select(&super::select(".eg")).next().unwrap();
        assert_eq!(
            super::text(node),
            "the blood platelets will agglutinate rapidly"
        );
        assert_eq!(
            super::definition_text(node),
            "the blood platelets will agglutinate rapidly"
        );
    }
}
