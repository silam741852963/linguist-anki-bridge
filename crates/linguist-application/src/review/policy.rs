//! Campaign decision policy (WP-24): the user's standing review preferences
//! from WP-20 to WP-23 as rules that fill a `plans resolve-batch` template.
//!
//! The policy is pure: it reads the template and the plan it was made from
//! and returns the decisions it can make plus every issue it cannot decide,
//! with a reason. It never invents content: each choice is one of the
//! template's own choices (or a source media role built from the document's
//! own evidence), so `resolve` revalidates every decision as for a reviewer.
use linguist_core::{
    LearningContent, LearningDocument,
    records::{MediaOwner, PlanRevision},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// `contracts/v2/review-policy.schema.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub schema_version: u16,
    /// Actor recorded on every policy decision.
    pub actor: String,
    /// SOURCE_ORDINAL=TASK entries for every native history review.
    pub history_map: Vec<String>,
    /// OCR image classes kept as the card's picture (vocabulary only).
    pub keep_picture_classes: Vec<String>,
    /// OCR image classes archived (not rendered).
    pub archive_picture_classes: Vec<String>,
    /// Keep the note's own recording and decline synthesized/dictionary audio.
    pub keep_own_audio: bool,
    /// Accept generated facts (the agent spot-checks a share of them).
    pub accept_generated_facts: bool,
    /// Issue codes closed with their first template choice.
    pub accept_first_template: Vec<String>,
    /// Issue codes always left to the agent.
    pub agent_codes: Vec<String>,
}

impl Policy {
    /// The policy WP-24 ships (`resources/policies/campaign-default.json`).
    pub fn builtin() -> Self {
        serde_json::from_str(include_str!(
            "../../../../resources/policies/campaign-default.json"
        ))
        .expect("builtin policy")
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err("REVIEW_POLICY_UNSUPPORTED_VERSION".into());
        }
        if self.actor.trim().is_empty() {
            return Err("REVIEW_POLICY_INVALID: actor is empty".into());
        }
        super::batch::parse_history_map(&self.history_map)?;
        let classes = [
            "illustration",
            "dictionary",
            "grammar",
            "mixed",
            "uncertain",
        ];
        for class in self
            .keep_picture_classes
            .iter()
            .chain(&self.archive_picture_classes)
        {
            if !classes.contains(&class.to_ascii_lowercase().as_str()) {
                return Err(format!(
                    "REVIEW_POLICY_INVALID: unknown image class {class}"
                ));
            }
        }
        if self.keep_picture_classes.iter().any(|c| {
            self.archive_picture_classes
                .iter()
                .any(|a| a.eq_ignore_ascii_case(c))
        }) {
            return Err("REVIEW_POLICY_INVALID: a class is both kept and archived".into());
        }
        Ok(())
    }
}

/// One review issue the policy left open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Undecided {
    pub document_id: uuid::Uuid,
    pub issue_id: String,
    pub code: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Filled {
    /// A resolution batch with only the decided entries (none: nothing to submit).
    pub batch: Option<Value>,
    pub decided: usize,
    pub undecided: Vec<Undecided>,
}

/// The OCR classification recorded for one source image, if it was inspected.
pub fn image_class(document: &LearningDocument, digest: &str) -> Option<String> {
    let field = format!("ocr:{digest}");
    document
        .evidence
        .iter()
        .filter(|e| e.field == field && e.region_id.is_none())
        .find_map(|e| {
            let claim: Value = serde_json::from_str(&e.claim).ok()?;
            claim["classification"]["class"].as_str().map(str::to_owned)
        })
}

/// A reading as spoken: no spaces, and no hyphens joining its words
/// (順風満帆 じゅんぷう-まんぱん is じゅんぷうまんぱん; the long-vowel mark ー
/// is a different character and stays).
fn spoken(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '\u{2010}' | '\u{2011}' | '\u{ff0d}'))
        .collect()
}

/// Katakana folded to hiragana (a reading written either way is the same).
fn hiragana(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{30a1}'..='\u{30f6}' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// A note's reading field as tiers of readings, best first: the whole field
/// without spaces (`だい どころ` is だいどころ); each part between separators or
/// line breaks,
/// without spaces (`に じゅう なな; に じゅう しち`); each space-separated word
/// (`そふ おじいさん`), only when nothing better matches.
fn readings(raw: &str) -> [Vec<String>; 3] {
    let clean =
        |v: Vec<String>| -> Vec<String> { v.into_iter().filter(|r| !r.is_empty()).collect() };
    [
        clean(vec![hiragana(&spoken(raw))]),
        clean(
            raw.split(|c: char| ",、;；/／・\n".contains(c))
                .map(|part| hiragana(&spoken(part)))
                .collect(),
        ),
        clean(raw.split_whitespace().map(hiragana).collect()),
    ]
}

fn is_stroke_gif(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".gif")
        && (lower.starts_with("lab_stroke_")
            || lower
                .trim_end_matches(".gif")
                .chars()
                .all(|c| c.is_ascii_hexdigit()))
}

/// The role a source image takes, or why the policy cannot say.
fn picture_role(
    policy: &Policy,
    document: &LearningDocument,
    asset: &linguist_core::records::MediaAsset,
) -> Result<&'static str, String> {
    let name = asset
        .original_filename
        .as_deref()
        .unwrap_or(&asset.filename);
    if is_stroke_gif(name) {
        return Ok("archive");
    }
    // Grammar screenshots are the OCR source; their text is the card.
    if matches!(document.content, LearningContent::Grammar(_)) {
        return Ok("archive");
    }
    // The OCR report writes classes in snake case (`illustration`).
    let listed = |list: &[String], class: &str| list.iter().any(|c| c.eq_ignore_ascii_case(class));
    match image_class(document, &asset.digest) {
        Some(class) if listed(&policy.keep_picture_classes, &class) => Ok("picture"),
        Some(class) if listed(&policy.archive_picture_classes, &class) => Ok("archive"),
        Some(class) => Err(format!(
            "IMAGE_CLASS_{}: look at the image and choose picture or archive",
            class.to_ascii_uppercase()
        )),
        None => Err(
            "IMAGE_NOT_CLASSIFIED: run with images.existing_policy=inspect or look at the image"
                .into(),
        ),
    }
}

/// True when the policy keeps one of the document's own pictures.
fn keeps_own_picture(policy: &Policy, document: &LearningDocument) -> bool {
    document.media.iter().any(|m| {
        m.owner == MediaOwner::Source
            && m.mime.starts_with("image/")
            && picture_role(policy, document, m) == Ok("picture")
    })
}

fn has_own_audio(document: &LearningDocument) -> bool {
    document
        .media
        .iter()
        .any(|m| m.owner == MediaOwner::Source && m.mime.starts_with("audio/"))
}

fn is_kanji(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '々')
}

/// Some occurrence of `word` in `phrase` is not glued to a neighbouring
/// kanji (a word that starts or ends in kana may touch kanji there).
fn stands_alone(phrase: &str, word: &str) -> bool {
    let (first, last) = (word.chars().next(), word.chars().last());
    // A noun written with trailing kana (物干し) is glued to a kanji or
    // katakana noun right after it (物干し台, 物干しロープ); a verb or
    // adjective ending (見る人, 高い山) is not, nor an adverb's (WP-24 378:
    // 前もって連絡する, いつの間にか眠って, 思わず笑う), nor a word that
    // ends in its particle (WP-24 2217: 別の方法, 別の日).
    let inflecting = last.is_some_and(|c| "るうくすつぬぶむぐいてでにとずかもばのな".contains(c));
    let katakana = |c: char| matches!(c, '\u{30a1}'..='\u{30fa}' | 'ー');
    // A number is written with its counter (384: 二十六人, 二十六歳); one
    // numeral alone is also a word's first kanji (一緒).
    if word.chars().count() > 1
        && word
            .chars()
            .all(|c| "〇一二三四五六七八九十百千万億".contains(c))
    {
        return phrase.contains(word);
    }
    // A large-number unit is written after its number (一兆円, 5兆): that
    // is the word, not a compound (WP-24 3999: every example of 兆 was
    // dropped).
    if matches!(word, "万" | "億" | "兆" | "京") {
        let digit = |c: char| {
            c.is_ascii_digit() || "〇一二三四五六七八九十百千０１２３４５６７８９".contains(c)
        };
        let chars: Vec<char> = phrase.chars().collect();
        let unit = word.chars().next().unwrap();
        return chars
            .iter()
            .enumerate()
            .any(|(i, c)| *c == unit && i > 0 && digit(chars[i - 1]));
    }
    // A quantity's bound ends its phrase: 十年以上取引している (402) is
    // "trade for over ten years", no compound 以上取引.
    const BOUNDS: [&str; 7] = ["以上", "以下", "以内", "未満", "以来", "程度", "前後"];
    // A time word is written right before a verbal noun without making a
    // compound with it: 明日発送します (428) is "ship tomorrow", no 日発送.
    const TIMES: [&str; 24] = [
        "明日", "今日", "昨日", "毎日", "毎朝", "毎晩", "今朝", "今晩", "今夜", "来週", "先週",
        "今週", "毎週", "来月", "先月", "今月", "毎月", "来年", "去年", "今年", "毎年", "翌日",
        "当日", "即日",
    ];
    // Words written after any noun without making a compound with it:
    // 当事者同士で解決する (419) is "settle among the parties".
    // A title after a role (教頭先生, 448: "the vice principal") is a form
    // of address, no compound either.
    const FOLLOWERS: [&str; 14] = [
        "同士", "自身", "全員", "以外", "以上", "以下", "以内", "未満", "以来", "先生", "様", "殿",
        "氏", "達",
    ];
    // A quantity (a numeral and its counter: 一口, 一杯, 二度) goes before
    // a verb: 一口食べる (417) is "eat a bite", no compound 一口食. A kanji
    // followed by okurigana, not by a particle, starts that verb.
    let quantity =
        word.chars().count() > 1 && first.is_some_and(|c| "一二三四五六七八九十".contains(c));
    let verb_after = |rest: &str| {
        let mut chars = rest.chars();
        chars.next().is_some_and(is_kanji)
            && chars.next().is_some_and(|c| {
                matches!(c, '\u{3041}'..='\u{3096}') && !"をがはのもへやにでとか".contains(c)
            })
    };
    phrase.match_indices(word).any(|(at, _)| {
        let before = phrase[..at].chars().last();
        let rest = &phrase[at + word.len()..];
        let after = rest.chars().next();
        // A verbal noun conjugated with する is the word used as a verb,
        // whatever kanji modifies it: 三人解雇した, 突然解雇されて (431).
        // A quantity, a numeral and its counter, modifies the word after
        // it: 三歳年長 (440) is "three years older", no compound 歳年長.
        let counted = {
            let mut back = phrase[..at].chars().rev();
            back.next().is_some_and(is_kanji)
                && back.next().is_some_and(|c| {
                    "一二三四五六七八九十百千万".contains(c)
                        || c.is_ascii_digit()
                        || ('０'..='９').contains(&c)
                })
        };
        let verbal = word.chars().count() > 1
            && last.is_some_and(is_kanji)
            && after.is_some_and(|c| "しさすせ".contains(c));
        let bounded = verbal
            || counted
            || BOUNDS
                .iter()
                .chain(TIMES.iter())
                .any(|b| phrase[..at].ends_with(b));
        !(first.is_some_and(is_kanji) && before.is_some_and(is_kanji) && !bounded)
            && !(last.is_some_and(is_kanji)
                && after.is_some_and(is_kanji)
                && !(quantity && verb_after(rest))
                && !FOLLOWERS.iter().any(|f| rest.starts_with(f)))
            && !(!inflecting
                && last.is_some_and(|c| !is_kanji(c))
                && after.is_some_and(|c| is_kanji(c) || katakana(c)))
    })
}

/// Words of three or more letters, lower case, without the commonest ones.
fn words(text: &str) -> std::collections::BTreeSet<String> {
    const COMMON: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "one",
        "one's",
        "someone",
        "something",
        "etc",
        "noun",
        "verb",
        "suru",
        "adjective",
        "adverb",
        "usually",
        "written",
        "using",
        "kana",
        "alone",
        "links",
        "details",
        "common",
        "word",
        "jlpt",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| w.chars().count() >= 3 && !COMMON.contains(w))
        .map(str::to_owned)
        .collect()
}

/// The sense, among templates of equal reading, whose definitions the OCR
/// text of the note's own images (a dictionary screenshot the learner kept)
/// covers best, when one is covered strictly better than every other.
/// Coverage is the share of the sense's words the text shows, not their
/// count: a screenshot of the whole entry shows every sense, and counting
/// words chose the longest definition (遠い got "far in quality, degree"
/// instead of "far; distant"); with every sense covered, none wins and the
/// first is taken. A first sense the text shows stays unless another sense
/// matches more of its words (円: "yen" before "circle").
fn screenshot_sense<'a>(
    vocab: &linguist_core::Vocabulary,
    document: &LearningDocument,
    matching: &[&'a Value],
) -> Option<&'a Value> {
    // A Wikipedia definition is an article title ("Soba"), no meaning: its
    // one word matches a screenshot better than "soba; Japanese buckwheat
    // noodles" does (444: 蕎麦 got "Soba"). It counts only alone.
    let wikipedia = |template: &Value| {
        let key = template["choice"]["value"]["key"]
            .as_str()
            .unwrap_or_default();
        vocab
            .dictionary
            .iter()
            .flat_map(|entry| &entry.senses)
            .any(|sense| {
                sense.key == key && sense.labels.iter().any(|l| l == "Wikipedia definition")
            })
    };
    let kept: Vec<&'a Value> = matching.iter().copied().filter(|t| !wikipedia(t)).collect();
    let matching: &[&'a Value] = if kept.is_empty() { matching } else { &kept };
    if matching.len() < 2 {
        return None;
    }
    // The entry, not what readers wrote under it: Mazii lists comments after
    // "N ý kiến đóng góp", and one comment's "moving gift" outvoted the
    // entry's "lễ mừng; chúc mừng" (400: 祝い got "congratulatory gift").
    let mut regions: Vec<_> = document.regions.iter().collect();
    regions.sort_by_key(|region| region.reading_order);
    let text = regions
        .iter()
        .take_while(|region| !comments_header(&region.text))
        .map(|region| region.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    // A page listing the entry's numbered senses ("1. counter for articles
    // … ② counter for military units") shows them all and names none: a
    // later sense quoted whole outscored the first one the page words
    // differently (WP-24 2856: 個 took "counter for military units").
    let numbered = |n: &str, circled: char| {
        text.contains(circled)
            || text
                .split_whitespace()
                .any(|w| w == format!("{n}.") || w.starts_with(&format!("{n}.")) && w.len() > 2)
    };
    if numbered("1", '①') && numbered("2", '②') {
        return None;
    }
    let seen = words(&text);
    if seen.is_empty() {
        return None;
    }
    let mut scored: Vec<(usize, usize, &'a Value)> = matching
        .iter()
        .map(|template| {
            let key = template["choice"]["value"]["key"]
                .as_str()
                .unwrap_or_default();
            let definitions = vocab
                .dictionary
                .iter()
                .flat_map(|entry| &entry.senses)
                .filter(|sense| sense.key == key)
                .flat_map(|sense| &sense.definitions)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let own = words(&definitions);
            let shared = own.intersection(&seen).count();
            (shared, own.len().max(1), *template)
        })
        .collect();
    // A page that shows one numbered sense ("1." and no "2.") whose text
    // covers several candidates shows what Jisho now splits: the first of
    // them is the sense on the page (WP-24 3308: むく's "1. to peel; to skin;
    // …; to bare (e.g. fangs); to open wide (e.g. eyes)" gave "to bare
    // (teeth)", one word better covered).
    if numbered("1", '①') && !numbered("2", '②') {
        let named: Vec<&(usize, usize, &'a Value)> = scored
            .iter()
            .filter(|(shared, total, _)| *shared >= 2 || (*shared > 0 && shared == total))
            .collect();
        if named.len() >= 2 {
            return Some(named[0].2);
        }
    }
    // The first sense, shown and matched by no other sense in more words,
    // stays: a short later sense ("circle", one word) is not better covered
    // than "yen (currency of Japan)" when the screenshot lists both (円).
    let (first, _, template) = scored[0];
    if first > 0 && scored.iter().all(|(shared, _, _)| *shared <= first) {
        return Some(template);
    }
    // Higher coverage first: a/b > c/d as a*d > c*b.
    scored.sort_by(|(a, b, _), (c, d, _)| (c * b).cmp(&(a * d)));
    let ((shared, total, best), (next, next_total, _)) = (scored[0], scored[1]);
    // One word in common names a sense only when it is the whole definition
    // ("circle"): a Vietnamese page's stray "sin" (OCR of "sẵn") gave 造る
    // "to commit (a sin, etc.)" over "to make" (474).
    let named = shared >= 2 || shared == total;
    (shared > 0 && named && shared * next_total > next * total).then_some(best)
}

/// The candidate whose entry a Japanese dictionary screenshot names in its
/// headword brackets (`びら【▽片／▽枚】`, OCR `【“ 片ノ “ 枚】`): the learner's
/// page settles which same-reading word the note is (WP-24, 2767: ビラ took
/// the common "villa"; the learner's page was 片／枚 "handbill"). Only one
/// entry may match; the first of its senses is taken.
fn headword_sense<'a>(
    vocab: &linguist_core::Vocabulary,
    document: &LearningDocument,
    matching: &[&'a Value],
) -> Option<&'a Value> {
    let kanji = |c: char| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}');
    let bracketed: Vec<String> = document
        .regions
        .iter()
        .flat_map(|region| {
            region
                .text
                .split('【')
                .skip(1)
                .filter_map(|rest| rest.split_once('】').map(|(inside, _)| inside.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect();
    if bracketed.is_empty() {
        return None;
    }
    let entry_of = |t: &Value| {
        let key = t["choice"]["value"]["key"].as_str().unwrap_or_default();
        vocab
            .dictionary
            .iter()
            .position(|entry| entry.senses.iter().any(|sense| sense.key == key))
    };
    let named: Vec<(&'a Value, usize)> = matching
        .iter()
        .copied()
        .filter_map(|t| {
            let at = entry_of(t)?;
            vocab.dictionary[at]
                .forms
                .iter()
                .any(|form| {
                    form.chars().any(kanji)
                        && bracketed
                            .iter()
                            .any(|inside| inside.contains(form.as_str()))
                })
                .then_some((t, at))
        })
        .collect();
    let (first, at) = *named.first()?;
    // Every candidate already in that entry: nothing to choose between
    // entries, and the sense within it is screenshot_sense's (得意).
    if !named.iter().all(|(_, other)| *other == at)
        || matching.iter().all(|t| entry_of(t) == Some(at))
    {
        return None;
    }
    let own: Vec<&'a Value> = named.iter().map(|(t, _)| *t).collect();
    Some(screenshot_sense(vocab, document, &own).unwrap_or(first))
}

/// The header of a dictionary page's reader comments ("Có 9 ý kiến đóng
/// góp", OCR "C6 9 y kién dong gop"), read without diacritics.
fn comments_header(text: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let plain: String = text
        .nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    plain.contains("kien dong gop")
}

/// A sense Jisho gives as a suffix after a verb's -masu stem (〜かねる).
fn auxiliary(vocab: &linguist_core::Vocabulary, key: Option<&str>) -> bool {
    let Some(key) = key else { return false };
    vocab
        .dictionary
        .iter()
        .filter_map(|entry| entry.metadata.get(&format!("sense:{key}:raw_json")))
        .flatten()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .any(|sense| {
            let has = |field: &str, text: &str| {
                sense[field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|v| v.contains(text))
            };
            has("parts_of_speech", "Suffix") && has("info", "-masu stem")
        })
}

/// A sense the dictionary writes in kana: its entry has no kanji form
/// (いいね "that's good"), or Jisho labels it "Usually written using kana
/// alone" (然う "so", 如何か "please"). An auxiliary or affix use (そう
/// "appearing that") is no word a kana note stands for.
fn kana_written(vocab: &linguist_core::Vocabulary, key: Option<&str>) -> bool {
    let Some(key) = key else { return false };
    let kanji = |c: char| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}');
    vocab.dictionary.iter().any(|entry| {
        entry.senses.iter().any(|sense| {
            sense.key == key
                && !sense.labels.iter().any(|label| {
                    matches!(
                        label.as_str(),
                        "Auxiliary" | "Suffix" | "Prefix" | "Counter"
                    )
                })
                && (!entry.forms.iter().any(|form| form.chars().any(kanji))
                    || sense
                        .labels
                        .iter()
                        .any(|label| label == "Usually written using kana alone"))
        })
    })
}

/// The forms of the entry holding this sense.
fn entry_forms<'a>(vocab: &'a linguist_core::Vocabulary, key: Option<&str>) -> &'a [String] {
    let Some(key) = key else { return &[] };
    vocab
        .dictionary
        .iter()
        .find(|entry| entry.senses.iter().any(|sense| sense.key == key))
        .map_or(&[], |entry| entry.forms.as_slice())
}

/// The sense carries this Jisho part-of-speech label.
fn labelled(vocab: &linguist_core::Vocabulary, key: Option<&str>, label: &str) -> bool {
    let Some(key) = key else { return false };
    vocab
        .dictionary
        .iter()
        .flat_map(|entry| &entry.senses)
        .any(|sense| sense.key == key && sense.labels.iter().any(|l| l == label))
}

/// Jisho marks the sense's entry as a common word.
fn common(vocab: &linguist_core::Vocabulary, key: Option<&str>) -> bool {
    let Some(key) = key else { return false };
    vocab.dictionary.iter().any(|entry| {
        entry.senses.iter().any(|sense| sense.key == key)
            && entry
                .metadata
                .get("is_common")
                .is_some_and(|v| v.iter().any(|x| x == "true"))
    })
}

/// The sense's entry is written in Latin letters only (ＬＡＭＰ, LAMP).
fn spelled_in_letters(vocab: &linguist_core::Vocabulary, key: Option<&str>) -> bool {
    let letter = |c: char| {
        c.is_ascii_alphabetic() || matches!(c, '\u{ff21}'..='\u{ff3a}' | '\u{ff41}'..='\u{ff5a}')
    };
    let forms = entry_forms(vocab, key);
    !forms.is_empty() && forms.iter().all(|form| form.chars().any(letter))
}

/// The sense's entry has this exact written form.
fn spelled_as(vocab: &linguist_core::Vocabulary, key: Option<&str>, expression: &str) -> bool {
    entry_forms(vocab, key)
        .iter()
        .any(|form| form == expression)
}

/// Jisho's note on a sense marks it as this spelling's ("esp. 遭う when in
/// kanji").
fn spelled_sense(vocab: &linguist_core::Vocabulary, key: Option<&str>) -> bool {
    let Some(key) = key else { return false };
    // Jisho writes it "esp. 遭う" or "usu. 臭う" (465: 臭う took 匂う's
    // "to be fragrant" over its own "to stink").
    let expression = vocab.expression.trim();
    let markers = [format!("esp. {expression}"), format!("usu. {expression}")];
    // The note on a sense sets one spelling apart from the entry's others,
    // so it speaks for a note written in a secondary spelling only: 丸 and
    // 歌う are their entries' main spellings, and "esp. 丸" (castle
    // enclosure, against 円) or "esp. 歌う, 詠う" (to sing of in a poem)
    // took a rare sense over "circle" and "to sing" (WP-24 2852, 2830).
    vocab
        .dictionary
        .iter()
        .filter(|entry| entry.forms.first().map(String::as_str) != Some(expression))
        .filter_map(|entry| entry.metadata.get(&format!("sense:{key}:raw_json")))
        .flatten()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .any(|sense| {
            sense["info"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|info| markers.iter().any(|marker| info.contains(marker.as_str())))
        })
}

/// The readings Jisho restricts a sense to (empty: every reading).
fn restricted_to(vocab: &linguist_core::Vocabulary, key: &str) -> Vec<String> {
    vocab
        .dictionary
        .iter()
        .filter_map(|entry| entry.metadata.get(&format!("sense:{key}:raw_json")))
        .flatten()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .flat_map(|sense| {
            sense["restrictions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A prefix, suffix or counter (副, 総, 代) is only ever written inside
/// compounds (副社長, 総人口, 電気代): the compound rules do not apply. Jisho
/// also labels a noun "used as a suffix" (485: 同士 in 友達同士, every
/// example of which was refused as a compound).
fn affix(vocab: &linguist_core::Vocabulary) -> bool {
    let expression = spoken(&vocab.expression);
    vocab
        .dictionary
        .iter()
        .filter(|entry| entry.forms.iter().any(|form| spoken(form) == expression))
        .flat_map(|entry| &entry.senses)
        .flat_map(|sense| &sense.labels)
        .any(|label| {
            matches!(label.as_str(), "Prefix" | "Suffix" | "Counter")
                || label.ends_with("used as a suffix")
                || label.ends_with("used as a prefix")
        })
}

/// An adverb (一応, 結構) goes before any word, a kanji verb or noun
/// included (394: 一応話せます was taken for a compound 一応話).
fn adverb(vocab: &linguist_core::Vocabulary) -> bool {
    let expression = spoken(&vocab.expression);
    vocab
        .dictionary
        .iter()
        .filter(|entry| entry.forms.iter().any(|form| spoken(form) == expression))
        .flat_map(|entry| &entry.senses)
        .any(|sense| {
            sense.key == vocab.sense_key && sense.labels.iter().any(|l| l.starts_with("Adverb"))
        })
}

/// Words of an English entry that stand for any object, not for themselves.
const ENGLISH_PLACEHOLDERS: [&str; 22] = [
    "something",
    "someone",
    "somebody",
    "sth",
    "sb",
    "sb's",
    "sth's",
    "someone's",
    "somebody's",
    "something's",
    "one's",
    "oneself",
    "yourself",
    "himself",
    "herself",
    "itself",
    "themselves",
    "anything",
    "anyone",
    "anybody",
    "somewhere",
    "doing",
];

/// True when an English sentence uses the entry `form`: each of its own words
/// appears, inflected or not. Placeholders and words in brackets stand for
/// any object, and a slash gives alternatives, so "ascribe something to
/// something" is used in "She ascribed her success to luck" and "foul
/// (something) up" in "They fouled it up" (WP-24 1612, 1630: the whole
/// phrase never appears, and every example was rejected).
fn english_uses(form: &str, sentence: &str) -> bool {
    let mut bare = String::new();
    let mut depth = 0usize;
    for c in form.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => bare.push(c),
            _ => bare.push(' '),
        }
    }
    let lower = sentence.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
        .filter(|w| !w.is_empty())
        .collect();
    let parts: Vec<&str> = words.iter().flat_map(|w| w.split('-')).collect();
    words.extend(parts);
    // A two-letter word (to, up, in) stands as it is; a longer one may be
    // inflected (die: died, ascribe: ascribed, carry: carried, stop: stopped).
    let found = |token: &str| {
        let token = token.trim_matches(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'));
        if token.chars().count() <= 2 {
            return words.contains(&token);
        }
        let stem = match token.chars().count() {
            3 => token,
            _ => token
                .strip_suffix('e')
                .or_else(|| token.strip_suffix('y'))
                .unwrap_or(token),
        };
        words.iter().any(|w| w.starts_with(stem))
    };
    // "A or B" is the alternatives A/B, as a slash is: "rule something or
    // someone out" asks for no "or" in its examples (WP-24 1793: every one
    // was rejected).
    let lower_form = bare.to_lowercase();
    let mut slots: Vec<String> = Vec::new();
    let mut raw = lower_form.split_whitespace().peekable();
    while let Some(token) = raw.next() {
        match (token, slots.last_mut(), raw.peek()) {
            ("or", Some(previous), Some(next)) => {
                previous.push('/');
                previous.push_str(next);
                raw.next();
            }
            _ => slots.push(token.to_owned()),
        }
    }
    let tokens: Vec<Vec<String>> = slots
        .iter()
        .map(|token| {
            token
                .split('/')
                .filter(|alt| !alt.is_empty() && !ENGLISH_PLACEHOLDERS.contains(alt))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        // A slot of placeholders only ("someone/something") is any object.
        .filter(|alternatives| !alternatives.is_empty())
        .collect();
    !tokens.is_empty()
        && tokens
            .iter()
            .all(|alternatives| alternatives.iter().any(|alt| found(alt)))
}

/// The forms a kana verb ending takes before its conjugation: the stem with
/// each kana of the ending's row, and its sound change (く: か き け こ い).
fn conjugated(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let Some((last, base)) = chars.split_last() else {
        return Vec::new();
    };
    let row: &[char] = match last {
        'く' => &['か', 'き', 'く', 'け', 'こ', 'い'],
        'ぐ' => &['が', 'ぎ', 'ぐ', 'げ', 'ご', 'い'],
        'す' => &['さ', 'し', 'す', 'せ', 'そ'],
        'つ' => &['た', 'ち', 'つ', 'て', 'と', 'っ'],
        'ぬ' => &['な', 'に', 'ぬ', 'ね', 'の', 'ん'],
        'ぶ' => &['ば', 'び', 'ぶ', 'べ', 'ぼ', 'ん'],
        'む' => &['ま', 'み', 'む', 'め', 'も', 'ん'],
        'う' => &['わ', 'い', 'う', 'え', 'お', 'っ'],
        'る' => &['ら', 'り', 'る', 'れ', 'ろ', 'っ'],
        _ => return Vec::new(),
    };
    if base.is_empty() {
        return Vec::new();
    }
    let base: String = base.iter().collect();
    row.iter().map(|k| format!("{base}{k}")).collect()
}

/// True when a generated collocation or nuance list names the expression
/// (or its reading) itself as a phrase or contrast.
fn repeats_the_word(document: &LearningDocument, field: &str, claim: &str) -> bool {
    let LearningContent::Vocabulary(vocab) = &document.content else {
        return false;
    };
    // An example of a word written in kanji uses the word, not only
    // compounds that hold it (球 drew 球体 and 球場).
    // An example uses the word at all, in some form (直ちに drew a sentence
    // with たちまち): its written form, its reading, or their stem.
    if field == "examples" && document.target_language.as_str().starts_with("en") {
        let Some(sentence) = serde_json::from_str::<Value>(claim)
            .ok()
            .and_then(|v| v["sentence"].as_str().map(str::to_owned))
        else {
            return false;
        };
        let forms = std::iter::once(&vocab.expression).chain(
            vocab
                .dictionary
                .iter()
                .filter(|entry| entry.senses.iter().any(|s| s.key == vocab.sense_key))
                .flat_map(|entry| &entry.forms),
        );
        return !forms.into_iter().any(|form| english_uses(form, &sentence));
    }
    if field == "examples" {
        let expression = spoken(&vocab.expression);
        let Some(sentence) = serde_json::from_str::<Value>(claim)
            .ok()
            .and_then(|v| v["sentence"].as_str().map(spoken))
        else {
            return false;
        };
        // A する verb conjugates its する (察して, 察した): its stem is
        // what comes before it.
        let stem = |t: &str| -> String {
            let chars: Vec<char> = t.chars().collect();
            if chars.len() > 2 && (t.ends_with("する") || t.ends_with("ずる")) {
                chars[..chars.len() - 2].iter().collect()
            } else if chars.len() > 1
                && chars
                    .last()
                    .is_some_and(|c| matches!(c, '\u{3040}'..='\u{309f}'))
            {
                chars[..chars.len() - 1].iter().collect()
            } else {
                t.to_owned()
            }
        };
        let reading = spoken(&vocab.reading);
        let mut forms = vec![
            expression.clone(),
            reading.clone(),
            stem(&expression),
            stem(&reading),
        ];
        // A verb in kana conjugates its last kana (むく: むいて, むいた;
        // かする: かすった). Its one-kana stem does not count alone, so the
        // stem with each kana of its ending's row does (WP-24 2203, 2207:
        // every example was dropped). A word ending in する is tried as a
        // godan verb too (かする is 掠る, not か + する).
        for word in [&expression, &reading] {
            forms.extend(conjugated(word));
        }
        // The written forms of the entry holding the selected sense count too:
        // a note written in kana (ほうとう) is used in kanji (宝刀) in a sentence.
        for form in vocab
            .dictionary
            .iter()
            .filter(|entry| entry.senses.iter().any(|s| s.key == vocab.sense_key))
            .flat_map(|entry| &entry.forms)
        {
            forms.push(spoken(form));
            forms.push(stem(&spoken(form)));
        }
        // A single kana (た from たま) matches anything: it does not count,
        // unless it is the word itself (the particles が and と: WP-24 4000,
        // 4003, every example was dropped).
        let telling =
            |f: &String| f.chars().count() > 1 || f.chars().any(is_kanji) || *f == expression;
        // A pattern written with 〜 (せっかく～～のに, 別に～～ない) is used
        // when its parts come in order; the whole never stands in a sentence
        // (WP-24 3659, 3677: every example was dropped).
        let parts: Vec<&str> = expression
            .split(['〜', '～', '~'])
            .filter(|p| !p.is_empty())
            .collect();
        let in_order = parts.len() > 1
            && parts.iter().any(|p| telling(&(*p).to_owned()))
            && parts
                .iter()
                .try_fold(0, |from, part| {
                    sentence[from..].find(part).map(|at| from + at + part.len())
                })
                .is_some();
        if !in_order
            && !forms
                .iter()
                .any(|f| telling(f) && sentence.contains(f.as_str()))
        {
            return true;
        }
        return !affix(vocab)
            && !adverb(vocab)
            && expression.chars().any(is_kanji)
            && sentence.contains(&expression)
            && !stands_alone(&sentence, &expression);
    }
    let key = match field {
        "collocations" => "phrase",
        "nuance" => "expression",
        _ => return false,
    };
    let own: Vec<String> = [&vocab.expression, &vocab.reading]
        .into_iter()
        .map(|t| spoken(t))
        .filter(|t| !t.is_empty())
        .collect();
    let Some(items) = serde_json::from_str::<Value>(claim)
        .ok()
        .and_then(|v| v.as_array().cloned())
    else {
        return false;
    };
    let phrases: Vec<String> = items
        .iter()
        .filter_map(|item| item[key].as_str().map(spoken))
        .collect();
    // The word itself, as a phrase or a contrast; one of its own forms is no
    // contrast (節約 and 節約する, 綺麗 and 綺麗な) and no collocation either
    // (遠慮する for 遠慮: the word with a suffix, WP-24 spot check).
    if phrases.iter().any(|p| own.contains(p)) {
        return true;
    }
    if phrases.iter().any(|p| {
        own.iter().any(|w| {
            p.strip_prefix(w.as_str()).is_some_and(|rest| {
                ["する", "します", "な", "だ", "です", "に", "の", "的"].contains(&rest)
            })
        })
    }) {
        return true;
    }
    if field != "collocations" {
        // Another spelling of the same word is no contrast (朝ご飯 and
        // 朝御飯): a form of a dictionary entry with the note's reading.
        let reading = hiragana(&spoken(&vocab.reading));
        let spellings: Vec<String> = vocab
            .dictionary
            .iter()
            .filter(|entry| {
                !reading.is_empty()
                    && entry
                        .readings
                        .iter()
                        .any(|r| hiragana(&spoken(r)) == reading)
            })
            .flat_map(|entry| entry.forms.iter().map(|f| spoken(f)))
            .collect();
        return phrases
            .iter()
            .any(|p| spellings.contains(p) || hiragana(p) == reading);
    }
    // A compound that holds the word's kanji is another word (体温 is not
    // a phrase of 体 read からだ): the written form must stand on its own.
    let expression = spoken(&vocab.expression);
    if !expression.is_empty()
        && !affix(vocab)
        && !adverb(vocab)
        && phrases
            .iter()
            .any(|p| p.contains(&expression) && !stands_alone(p, &expression))
    {
        return true;
    }
    // The same phrase twice.
    let unique: std::collections::BTreeSet<&String> = phrases.iter().collect();
    if unique.len() != phrases.len() {
        return true;
    }
    // A collocation of the word contains the word: its written form, its
    // reading, or (inflecting words) their stem without the last kana.
    let stems: Vec<String> = own
        .iter()
        .flat_map(|w| {
            let mut forms = vec![w.to_lowercase()];
            let chars: Vec<char> = w.chars().collect();
            // A する verb's stem is what comes before する (察して).
            if chars.len() > 2 && (w.ends_with("する") || w.ends_with("ずる")) {
                forms.push(chars[..chars.len() - 2].iter().collect());
            }
            if chars.len() > 1
                && chars
                    .last()
                    .is_some_and(|c| matches!(c, '\u{3040}'..='\u{309f}'))
            {
                forms.push(chars[..chars.len() - 1].iter().collect());
            }
            if w.is_ascii() && chars.len() > 4 {
                forms.push(w.to_lowercase().chars().take(4).collect());
            }
            forms
        })
        .filter(|f| !f.is_empty())
        .collect();
    phrases.iter().any(|p| {
        !stems
            .iter()
            .any(|stem| p.to_lowercase().contains(stem.as_str()))
    })
}

/// Decide one template entry; `Err` is the reason it stays open.
fn decide(
    policy: &Policy,
    plan: &PlanRevision,
    document: &LearningDocument,
    entry: &Value,
) -> Result<Value, String> {
    let issue = &entry["options"]["issue"];
    let code = issue["code"].as_str().unwrap_or_default();
    let templates: Vec<&Value> = entry["options"]["templates"]
        .as_array()
        .map(|t| t.iter().collect())
        .unwrap_or_default();
    let choice = |t: &Value| t["choice"].clone();
    // The classification review asks how the image is used; a recorded
    // role for the same image answers it (WP-24, 1442: ダウンロード's
    // download icon was set as its picture, and the classification review
    // still sent the note to the agent a second time). On a vocabulary note
    // the OCR text is not used, so accepting the template records the use.
    if code == "IMAGE_CLASSIFICATION_REVIEW"
        && let Some(digest) = issue["field"].as_str().and_then(|f| f.strip_prefix("ocr:"))
        && document
            .reviews
            .iter()
            .chain(&plan.review_decisions)
            .any(|r| {
                matches!(&r.choice, linguist_core::records::ReviewChoice::SourceMediaRole {
                    asset_digest, ..
                } if asset_digest == digest)
            })
        && let Some(t) = templates.first()
    {
        return Ok(choice(t));
    }
    if policy.agent_codes.iter().any(|c| c == code) {
        return Err("AGENT_CODE".into());
    }
    match code {
        "DICTIONARY_SENSE_REVIEW" => {
            if templates.is_empty() {
                return Err("NO_SENSE_CANDIDATE".into());
            }
            let LearningContent::Vocabulary(vocab) = &document.content else {
                return Err("NOT_VOCABULARY".into());
            };
            // A word written in kana alone is its own reading (WP-24: こらえる,
            // やがて and レントゲン came with no reading or pronunciation).
            let kana = |c: char| matches!(c, '\u{3041}'..='\u{309f}' | '\u{30a0}'..='\u{30ff}');
            let expression = vocab.expression.trim();
            let raw = if !vocab.reading.is_empty() {
                &vocab.reading
            } else if !vocab.pronunciation.trim().is_empty() {
                &vocab.pronunciation
            } else if !expression.is_empty() && expression.chars().all(kana) {
                &vocab.expression
            } else {
                &vocab.pronunciation
            };
            // The sense whose reading is the note's own, in dictionary order
            // (common senses first); without a reading match only a single
            // candidate is taken.
            // Equal, never a prefix: だいどこ is not 台所's だいどころ.
            // The whole field first (`から だ` is からだ), then separated
            // readings, then space-separated words.
            let mut own_readings = readings(raw).to_vec();
            // A する verb form looked up by its stem (メモします as メモ) is
            // read without its ending too.
            let word = linguist_core::review::dictionary_form(vocab);
            if let Some(ending) = vocab.expression.trim().strip_prefix(word.as_str())
                && !ending.is_empty()
            {
                let stems: Vec<Vec<String>> = own_readings
                    .iter()
                    .map(|tier| {
                        tier.iter()
                            .filter_map(|r| r.strip_suffix(ending).map(str::to_owned))
                            .filter(|r| !r.is_empty())
                            .collect()
                    })
                    .collect();
                own_readings.extend(stems);
            }
            // An era name (治安 read じあん: "Jian era (1021.2.2-1024.7.13)")
            // is no word a learner studies: a reading that only it matches
            // is a misread one (442: the word is ちあん, "public order"),
            // so the agent decides.
            let era = |t: &Value| {
                t["definitions"]
                    .as_array()
                    .and_then(|d| d.first())
                    .and_then(Value::as_str)
                    .is_some_and(|d| {
                        d.split_once(" era (")
                            .is_some_and(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()))
                    })
            };
            let equal = |wanted: &[String]| -> Vec<&Value> {
                templates
                    .iter()
                    .copied()
                    .filter(|t| !era(t))
                    .filter(|t| {
                        t["reading"].as_str().is_some_and(|r| {
                            let r = hiragana(&spoken(r));
                            !r.is_empty() && wanted.contains(&r)
                        })
                    })
                    .collect()
            };
            if let Some(mut matching) = own_readings
                .iter()
                .map(|tier| equal(tier))
                .find(|matching| !matching.is_empty())
            {
                // A sense already chosen stays: a redraft of the examples
                // leaves the sense review stale, and deciding it again by
                // dictionary order undid the agent's choice (414: 桁 went
                // back from "digit" to "column; beam"). A new or requeued
                // note has no sense key, so the rules below decide it.
                let current = vocab.sense_key.trim();
                if !current.is_empty()
                    && let Some(kept) = matching
                        .iter()
                        .copied()
                        .find(|t| t["choice"]["value"]["key"].as_str() == Some(current))
                {
                    return Ok(choice(kept));
                }
                // The note's pronunciation file names its spelling
                // (pronunciation_ja_剥く.mp3): a kana note is that entry, not
                // the one listed first (向く), and none of the kana rules
                // below apply, since the word is written in kanji (WP-24
                // 3203: むく took 剥く's "to bare (teeth)", the only sense
                // "usually written using kana alone"; 3204 かする took 課する
                // over 掠る).
                let kanji = |c: char| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}');
                let spelled_by_audio: Vec<String> = document
                    .media
                    .iter()
                    .filter_map(|m| m.original_filename.as_deref())
                    .filter_map(|name| name.strip_prefix("pronunciation_ja_"))
                    .filter_map(|name| name.rsplit_once('.').map(|(stem, _)| stem.to_owned()))
                    .filter(|stem| stem.chars().any(kanji))
                    .collect();
                let audio_entry = |t: &Value| {
                    let key = t["choice"]["value"]["key"].as_str().unwrap_or_default();
                    vocab.dictionary.iter().any(|entry| {
                        entry.senses.iter().any(|sense| sense.key == key)
                            && entry.forms.iter().any(|f| spelled_by_audio.contains(f))
                    })
                };
                let named_by_audio = matching.iter().any(|t| audio_entry(t));
                if named_by_audio {
                    matching.retain(|t| audio_entry(t));
                }
                // A one-kanji word read as a counter: 杯 read はい took
                // "sake cup", a sense Jisho also lists under さかずき, so its
                // examples read さかずき. Its first sense gives way to the
                // reading's counter when another reading shares it. Only
                // then: 兄 あに shares "older brother" with にい and けい, and
                // dropping it left "brother-in-law".
                let shared = |t: &Value| {
                    !t["definitions"].is_null()
                        && templates.iter().any(|u| {
                            u["reading"] != t["reading"] && u["definitions"] == t["definitions"]
                        })
                };
                let counter = |t: &Value| {
                    t["definitions"]
                        .as_array()
                        .and_then(|d| d.first())
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.starts_with("counter for"))
                };
                // A first sense Jisho restricts to this very reading is its
                // own (406: 粒 "grain; bead; drop" for つぶ, つび and つぼ),
                // whatever other reading lists it too.
                let own = |t: &Value| {
                    let key = t["choice"]["value"]["key"].as_str().unwrap_or_default();
                    let reading = t["reading"].as_str().map(|r| hiragana(&spoken(r)));
                    restricted_to(vocab, key)
                        .iter()
                        .any(|r| Some(hiragana(&spoken(r))) == reading)
                };
                if expression.chars().count() == 1
                    && shared(matching[0])
                    && !own(matching[0])
                    && let Some(at) = matching.iter().position(|t| counter(t))
                {
                    matching.swap(0, at);
                }
                // Several senses share the reading: the one the learner's own
                // dictionary screenshot names (its OCR text) wins outright;
                // otherwise dictionary order (WP-24: 得意 took "pride" when
                // the screenshot said "one's strong point").
                // A screenshot in the learner's own language (Vietnamese
                // dictionary pages on most notes) matches no English sense:
                // dictionary order then decides. Sending those to the agent
                // (382, 引き落とす "direct debit") put half of a batch on it
                // for senses the first one got right (鋼, 鉄, 国家).
                // A word read as a verb is not first its auxiliary use: Jisho
                // lists 兼ねる's "to be unable to" (a suffix after a verb's
                // -masu stem, 決めかねる) before "to serve two or more
                // functions" (409: the learner's note says 兼, "combine").
                if auxiliary(vocab, matching[0]["choice"]["value"]["key"].as_str())
                    && let Some(at) = matching
                        .iter()
                        .position(|t| !auxiliary(vocab, t["choice"]["value"]["key"].as_str()))
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // A word the learner wrote in kana alone is the one the
                // dictionary writes in kana, not a kanji word that happens to
                // share the reading (WP-24: そう took 僧 "monk", どうか 銅貨
                // "copper coin", いいね 言い値 "asking price").
                let key = |t: &Value| t["choice"]["value"]["key"].as_str().map(str::to_owned);
                // A kana word is not an acronym the dictionary spells in Latin
                // letters and reads the same (WP-24, 2725: ランプ took ＬＡＭＰ,
                // "solution stack of free, open source software", over the
                // entry written ランプ, "lamp; light").
                if !named_by_audio
                    && !word.is_empty()
                    && word.chars().all(kana)
                    && spelled_in_letters(vocab, key(matching[0]).as_deref())
                    && let Some(at) = matching
                        .iter()
                        .position(|t| spelled_as(vocab, key(t).as_deref(), &word))
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // A candidate in the note's own script (see the script rule
                // below); the kana rules promote only those, or a common
                // katakana loanword the reading folds to (フル "full") took
                // (Nを) ふる's place first and the valency rule never ran
                // (WP-24 3013).
                let own = |r: &str| {
                    let r = spoken(r);
                    r == spoken(raw) || r == spoken(expression)
                };
                let script = |t: &Value| {
                    t["reading"].as_str().is_some_and(own)
                        || t["choice"]["value"]["key"].as_str().is_some_and(|key| {
                            vocab.dictionary.iter().any(|entry| {
                                entry.senses.iter().any(|sense| sense.key == key)
                                    && entry.readings.iter().any(|r| own(r))
                            })
                        })
                };
                // A rare word Jisho writes in kana does not pass a common one
                // written in kanji: かさ took 毬 "cone (e.g. pine)" over 傘
                // "umbrella" (WP-24 2867).
                let first_common = common(vocab, key(matching[0]).as_deref());
                if !named_by_audio
                    && !word.is_empty()
                    && word.chars().all(kana)
                    && !kana_written(vocab, key(matching[0]).as_deref())
                    && let Some(at) = matching.iter().position(|t| {
                        kana_written(vocab, key(t).as_deref())
                            && script(t)
                            && (!first_common || common(vocab, key(t).as_deref()))
                    })
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // A particle hint in the note names the verb's valency: (Nを)
                // ふる is 振る "to wave", transitive, not 降る "to fall"
                // that Jisho lists first (WP-24 2801); (Nが) asks the
                // intransitive one.
                let wanted = if vocab.expression.contains("を)")
                    || vocab.expression.contains("を）")
                {
                    Some(("Transitive verb", "Intransitive verb"))
                } else if vocab.expression.contains("が)") || vocab.expression.contains("が）") {
                    Some(("Intransitive verb", "Transitive verb"))
                } else {
                    None
                };
                if let Some((want, other)) = wanted
                    && labelled(vocab, key(matching[0]).as_deref(), other)
                    && !labelled(vocab, key(matching[0]).as_deref(), want)
                    && let Some(at) = matching
                        .iter()
                        .position(|t| labelled(vocab, key(t).as_deref(), want))
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // Among kana-written words, a rare one Jisho lists first gives
                // way to the common word (WP-24, 2748: アマ took 阿媽 "amah",
                // the learner's screenshot said "amateur", Jisho's common アマ).
                if !named_by_audio
                    && !word.is_empty()
                    && word.chars().all(kana)
                    && !common(vocab, key(matching[0]).as_deref())
                    && let Some(at) = matching.iter().position(|t| {
                        common(vocab, key(t).as_deref())
                            && kana_written(vocab, key(t).as_deref())
                            && script(t)
                    })
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // A note written as a する verb (セットする) is the verb: a
                // noun sense first in the entry ("set (of things); combo")
                // gives way to its first sense marked "Suru verb" ("setting
                // up; preparing"), or every example uses the noun (WP-24
                // 2279).
                let suru = |t: &Value| {
                    let key = t["choice"]["value"]["key"].as_str().unwrap_or_default();
                    vocab.dictionary.iter().any(|entry| {
                        entry.senses.iter().any(|sense| {
                            sense.key == key && sense.labels.iter().any(|l| l == "Suru verb")
                        })
                    })
                };
                if expression.ends_with("する")
                    && word.as_str() != expression
                    && !suru(matching[0])
                    && let Some(at) = matching.iter().position(|t| suru(t))
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // Katakana and hiragana fold together to match a reading, but
                // a kana word is written in one script: ほっと is "with a
                // feeling of relief", not ホット "hot" (WP-24 2166, which
                // took the loanword because it came first). A candidate in
                // the note's own script wins over one in the other. An entry
                // that lists the reading in both scripts is in the note's
                // script too: じんじん "tingling" is Jisho's ジンジン, じんじん,
                // and the rule handed the word to 陣々 "each encampment"
                // (WP-24 2995).
                // Among those, a kana-written word comes before a kanji word
                // read the same: かんかん is カンカン "furious", not 漢奸
                // "Chinese traitor" next after the can-can (WP-24 3672).
                if !word.is_empty()
                    && word.chars().all(kana)
                    && !script(matching[0])
                    && let Some(at) = matching
                        .iter()
                        .position(|t| script(t) && kana_written(vocab, key(t).as_deref()))
                        .or_else(|| matching.iter().position(|t| script(t)))
                {
                    let main = matching.remove(at);
                    matching.insert(0, main);
                }
                // Jisho notes a sense as the spelling's own ("esp. 遭う when
                // in kanji"): 遭う is "to have (an accident)", not 会う's
                // "to meet" (408: 山道で見知らぬ人に遭った).
                let spelled = matching
                    .iter()
                    .copied()
                    .find(|t| spelled_sense(vocab, t["choice"]["value"]["key"].as_str()));
                return Ok(choice(
                    headword_sense(vocab, document, &matching)
                        .or_else(|| screenshot_sense(vocab, document, &matching))
                        .or(spelled)
                        .unwrap_or(matching[0]),
                ));
            }
            if templates.iter().all(|t| t["reading"].is_null()) {
                return Ok(choice(templates[0]));
            }
            // Every candidate under one reading (一人っ子: ひとりっこ, with a
            // pronunciation field in kanji): no reading is left to decide, so
            // dictionary order chooses, as among equal readings.
            let reading = |t: &Value| t["reading"].as_str().map(|r| hiragana(&spoken(r)));
            // The field is there but holds no kana reading (whole, or between
            // separators; a lone syllable split off by a space does not count).
            let unusable = !raw.trim().is_empty()
                && !own_readings.iter().take(2).flatten().any(|r| {
                    !r.is_empty()
                        && r.chars()
                            .all(|c| matches!(c, '\u{3041}'..='\u{309f}' | 'ー'))
                });
            if templates.len() == 1
                || unusable
                    && templates
                        .iter()
                        .all(|t| reading(t).is_some() && reading(t) == reading(templates[0]))
            {
                return Ok(choice(
                    screenshot_sense(vocab, document, &templates).unwrap_or(templates[0]),
                ));
            }
            Err("SENSE_READING_UNMATCHED: no candidate reading equals the note's reading".into())
        }
        "SOURCE_MEDIA_CONTENT_REVIEW" | "SOURCE_MEDIA_FORMAT_REVIEW" => {
            let field = issue["field"].as_str().unwrap_or_default();
            let asset = document
                .media
                .iter()
                .find(|m| m.original_filename.as_deref() == Some(field) || m.filename == field)
                .ok_or("SOURCE_ASSET_NOT_FOUND")?;
            let evidence = document
                .evidence
                .iter()
                .find(|e| {
                    e.field == "media_format"
                        && matches!(&e.target, Some(linguist_core::records::EvidenceTarget::MediaAsset { digest }) if *digest == asset.digest)
                })
                .ok_or("SOURCE_MEDIA_EVIDENCE_MISSING")?;
            let role = if code == "SOURCE_MEDIA_FORMAT_REVIEW" {
                "archive"
            } else if asset.mime.starts_with("audio/") {
                if policy.keep_own_audio {
                    "audio"
                } else {
                    "archive"
                }
            } else if asset.mime.starts_with("image/") {
                picture_role(policy, document, asset)?
            } else {
                "archive"
            };
            let source_id = issue["source_refs"][0].clone();
            Ok(json!({"decision": "source_media_role", "value": {
                "source_id": source_id, "asset_digest": asset.digest,
                "original_filename": field, "evidence_id": evidence.id, "role": role,
                "attribution": "User's own collection media (previous note).", "license": null}}))
        }
        "IMAGE_CANDIDATE_REVIEW" => {
            let refs = issue["source_refs"].as_array().cloned().unwrap_or_default();
            let value = if keeps_own_picture(policy, document) {
                String::new()
            } else {
                refs.first()
                    .and_then(Value::as_str)
                    .ok_or("NO_IMAGE_CANDIDATE")?
                    .to_owned()
            };
            Ok(json!({"decision": "media", "value": value}))
        }
        "AUDIO_CANDIDATE_REVIEW" => {
            let refs = issue["source_refs"].as_array().cloned().unwrap_or_default();
            let decline = policy.keep_own_audio
                && matches!(document.content, LearningContent::Vocabulary(_))
                && has_own_audio(document);
            let value = if decline {
                String::new()
            } else {
                refs.first()
                    .and_then(Value::as_str)
                    .ok_or("NO_AUDIO_CANDIDATE")?
                    .to_owned()
            };
            Ok(json!({"decision": "media", "value": value}))
        }
        "GENERATED_FACT_REVIEW" => {
            if !policy.accept_generated_facts {
                return Err("GENERATED_FACTS_NEED_REVIEW".into());
            }
            // A collocation or contrast that is the word itself is a known
            // local-model failure (WP-20): reject it mechanically.
            if let Some(rejected) = templates
                .iter()
                .find(|t| t["choice"]["decision"] == "content_rejected")
                && let Some(id) = rejected["choice"]["value"]["evidence_id"].as_str()
                && let Some(evidence) = document.evidence.iter().find(|e| e.id.to_string() == id)
                && repeats_the_word(document, &evidence.field, &evidence.claim)
            {
                return Ok(choice(rejected));
            }
            templates
                .iter()
                .find(|t| t["choice"]["decision"] == "content_verified")
                .map(|t| choice(t))
                .ok_or("NO_VERIFY_TEMPLATE".into())
        }
        // OCR text of a vocabulary picture is evidence only (the card's
        // content comes from the dictionary); grammar cards are made of it,
        // so the agent compares it with the screenshot.
        "OCR_TEXT_REVIEW" | "OCR_FAILED_REVIEW" => match document.content {
            LearningContent::Vocabulary(_) => templates
                .first()
                .map(|t| choice(t))
                .ok_or("NO_TEMPLATE".into()),
            LearningContent::Grammar(_) => Err("GRAMMAR_OCR_NEEDS_AGENT".into()),
            // A drill's text was written from the page by its reviewer
            // (WP-28); the OCR is evidence only, as on a vocabulary note.
            LearningContent::Drill(_) => templates
                .first()
                .map(|t| choice(t))
                .ok_or("NO_TEMPLATE".into()),
        },
        "GRAMMAR_SPLIT_NATIVE_REVIEW" => plan
            .grammar_groups
            .iter()
            .find(|g| g.units.contains(&document.id))
            .map(|g| json!({"decision": "anchor", "value": g.anchor_document}))
            .ok_or("NO_SPLIT_GROUP".into()),
        _ if policy.accept_first_template.iter().any(|c| c == code) => templates
            .first()
            .map(|t| choice(t))
            .ok_or("NO_TEMPLATE".into()),
        _ => Err("NO_RULE".into()),
    }
}

/// Fill `template` (from `batch::template`) for `plan`.
pub fn fill(policy: &Policy, plan: &PlanRevision, template: &Value) -> Result<Filled, String> {
    policy.validate()?;
    let mut decided = Vec::new();
    let mut undecided = Vec::new();
    for entry in template["decisions"].as_array().into_iter().flatten() {
        let document_id: uuid::Uuid = serde_json::from_value(entry["document_id"].clone())
            .map_err(|_| "REVIEW_TEMPLATE_INVALID")?;
        let issue_id = entry["issue_id"].as_str().unwrap_or_default().to_owned();
        let code = entry["options"]["issue"]["code"]
            .as_str()
            .unwrap_or_else(|| issue_id.split(':').next().unwrap_or_default())
            .to_owned();
        let mut out = json!({
            "document_id": entry["document_id"],
            "issue_id": entry["issue_id"],
            "input_digest": entry["input_digest"],
        });
        if entry.get("history_map").is_some() {
            // The map names vocabulary tasks; a grammar note's single card
            // is its Recognition card (Grammar v4 has no other task), a
            // drill's its Production card (WP-28).
            let content = plan
                .documents
                .iter()
                .find(|d| d.id == document_id)
                .map(|d| &d.content);
            out["history_map"] = match content {
                Some(LearningContent::Grammar(_)) => json!(["0=recognition"]),
                Some(LearningContent::Drill(_)) => json!(["0=production"]),
                _ => json!(policy.history_map),
            };
            decided.push(out);
            continue;
        }
        if entry["expect_resolved"] == true {
            out["expect_resolved"] = true.into();
            decided.push(out);
            continue;
        }
        let document = plan
            .documents
            .iter()
            .find(|d| d.id == document_id)
            .ok_or("REVIEW_DOCUMENT_NOT_FOUND")?;
        match decide(policy, plan, document, entry) {
            Ok(choice) => {
                out["choice"] = choice;
                decided.push(out);
            }
            Err(reason) => undecided.push(Undecided {
                document_id,
                issue_id,
                code,
                reason,
            }),
        }
    }
    // An assertion whose document has an undecided issue cannot be checked
    // yet; it waits with the rest of that document.
    let blocked: std::collections::BTreeSet<uuid::Uuid> =
        undecided.iter().map(|u| u.document_id).collect();
    decided.retain(|d| {
        !(d["expect_resolved"] == true
            && serde_json::from_value::<uuid::Uuid>(d["document_id"].clone())
                .is_ok_and(|id| blocked.contains(&id)))
    });
    let count = decided.len();
    let only_assertions = decided.iter().all(|d| d["expect_resolved"] == true);
    let batch = (!decided.is_empty() && !only_assertions).then(|| {
        json!({
            "schema_version": 2,
            "base_revision": template["base_revision"],
            "base_digest": template["base_digest"],
            "actor": policy.actor,
            "decisions": decided,
        })
    });
    Ok(Filled {
        batch,
        decided: if only_assertions { 0 } else { count },
        undecided,
    })
}

#[cfg(test)]
mod compound_tests {
    use super::stands_alone;

    #[test]
    fn a_word_inside_a_compound_does_not_stand_alone() {
        // Kanji words (WP-24: 体温 for 体, 球体 and 球場 for 球).
        assert!(!stands_alone("体温を測る", "体"));
        assert!(!stands_alone("この球体は滑らかだ。", "球"));
        assert!(stands_alone("野球の球を投げた。", "球"));
        // A noun with trailing kana glued to a noun (物干し台, 物干しロープ).
        assert!(!stands_alone("物干し台", "物干し"));
        assert!(!stands_alone("物干しロープ", "物干し"));
        assert!(stands_alone("物干しに干す", "物干し"));
        // A number takes its counter (384).
        assert!(stands_alone("学生が二十六人います。", "二十六"));
        assert!(stands_alone("来月、二十六歳になります。", "二十六"));
        // An adverb before a verb is a phrase (378: 前もって, いつの間にか).
        assert!(stands_alone("前もって連絡してね。", "前もって"));
        assert!(stands_alone("いつの間にか眠ってしまった。", "いつの間にか"));
        assert!(stands_alone("思わず笑ってしまった。", "思わず"));
        // A verb or adjective before a noun is a phrase.
        assert!(stands_alone("見る人", "見る"));
        assert!(stands_alone("高い山に登る", "高い"));
        // WP-24 (402): a quantity's bound ends its phrase.
        assert!(stands_alone("この会社とは十年以上取引しています。", "取引"));
        assert!(stands_alone("三日以内返品できます。", "返品"));
        assert!(!stands_alone("外国為替取引", "取引"));
        // WP-24 (419): 同士, 自身 and the like follow any noun.
        assert!(stands_alone(
            "この問題は当事者同士で解決してください。",
            "当事者"
        ));
        assert!(stands_alone("社員以外は入れません。", "社員"));
        assert!(!stands_alone("当事者能力がない", "当事者"));
        // WP-24 (417): a quantity goes before a verb, not before a noun.
        assert!(stands_alone("このパン、一口食べてみて。", "一口"));
        assert!(stands_alone("お茶を一杯飲んだ。", "一杯"));
        assert!(!stands_alone("一口目に気づいた。", "一口"));
        assert!(!stands_alone("一口坂を上る", "一口"));
        assert!(stands_alone("ご注文の商品は明日発送します。", "発送"));
        assert!(!stands_alone("海外発送は別料金です。", "発送"));
        assert!(stands_alone("会社は従業員を三人解雇した。", "解雇"));
        assert!(stands_alone(
            "彼は突然解雇されて、次の仕事を探している。",
            "解雇"
        ));
        assert!(!stands_alone("解雇者の数が増えた。", "雇"));
        assert!(stands_alone("彼は私より三歳年長です。", "年長"));
        assert!(stands_alone("五歳年長", "年長"));
        assert!(stands_alone("2歳年長", "年長"));
        assert!(!stands_alone("最年長の選手", "年長"));
        assert!(stands_alone("教頭先生に相談してみます。", "教頭"));
        assert!(stands_alone("部長様からお電話です。", "部長"));
        assert!(!stands_alone("教頭職に就いた。", "教頭"));
    }

    #[test]
    fn an_english_example_uses_a_phrase_with_placeholders_inflected() {
        use super::english_uses;
        // WP-24 1630, 1612: every example of these was rejected.
        assert!(english_uses(
            "ascribe something to something",
            "She ascribed her success to years of practice."
        ));
        assert!(english_uses(
            "ascribe something to someone/something",
            "The delay was ascribed to bad weather."
        ));
        assert!(english_uses(
            "foul (something) up",
            "They fouled the plans up."
        ));
        assert!(english_uses("foul (something) up", "Don't foul it up!"));
        // WP-24 1793: "or" joins alternatives, as a slash does.
        assert!(english_uses(
            "rule something or someone out",
            "Police have ruled out foul play."
        ));
        assert!(english_uses("rise or fall", "Prices are falling."));
        assert!(!english_uses(
            "rule something or someone out",
            "The king ruled for forty years."
        ));
        // Inflected single words.
        assert!(english_uses("carry", "She carried the box upstairs."));
        assert!(english_uses("die", "The plant died in winter."));
        assert!(english_uses(
            "well dressed",
            "She always looks well-dressed."
        ));
        assert!(english_uses("hoo-ha", "What's all the hoo-ha about?"));
        // The word is missing, or only a two-letter word of it is there.
        assert!(!english_uses(
            "ascribe something to something",
            "She owed it to luck."
        ));
        assert!(!english_uses("foul (something) up", "They messed it up."));
        assert!(!english_uses("dump", "He dropped his bags."));
        // A placeholder alone is no word to look for.
        assert!(!english_uses("something", "Something happened."));
    }

    #[test]
    fn a_number_unit_after_its_number_stands_alone() {
        assert!(super::stands_alone("予算は一兆円を超えた。", "兆"));
        assert!(super::stands_alone("売上は5兆円だった。", "兆"));
        assert!(!super::stands_alone("兆候が見える。", "兆"));
    }

    #[test]
    fn a_one_kana_word_is_used_by_a_sentence_holding_it() {
        use super::repeats_the_word;
        use linguist_core::{LearningContent, LearningDocument};
        let mut document = LearningDocument::from_json(include_bytes!(
            "../../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        if let LearningContent::Vocabulary(v) = &mut document.content {
            v.expression = "が".into();
            v.reading = "が".into();
            v.dictionary.clear();
        }
        let claim = |s: &str| serde_json::json!({"sentence": s, "translation": "x"}).to_string();
        assert!(!repeats_the_word(
            &document,
            "examples",
            &claim("雨が降っています。")
        ));
        assert!(repeats_the_word(
            &document,
            "examples",
            &claim("雨は降っています。")
        ));
    }

    #[test]
    fn a_pattern_with_a_wave_dash_is_used_when_its_parts_come_in_order() {
        let mut document = LearningDocument::from_json(include_bytes!(
            "../../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        if let LearningContent::Vocabulary(v) = &mut document.content {
            v.expression = "せっかく～～のに".into();
            v.reading = String::new();
            v.dictionary.clear();
        }
        use super::repeats_the_word;
        use linguist_core::{LearningContent, LearningDocument};
        let claim = |s: &str| serde_json::json!({"sentence": s, "translation": "x"}).to_string();
        assert!(!repeats_the_word(
            &document,
            "examples",
            &claim("せっかく作ったのに、誰も食べてくれなかった。")
        ));
        assert!(repeats_the_word(
            &document,
            "examples",
            &claim("のに、せっかく作った。")
        ));
    }

    #[test]
    fn an_example_with_the_word_only_inside_compounds_is_rejected() {
        let mut document = linguist_core::LearningDocument::from_json(include_bytes!(
            "../../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
            panic!()
        };
        v.expression = "球".into();
        v.reading = "たま".into();
        let example = |s: &str| format!(r#"{{"sentence":"{s}","translation":"x"}}"#);
        let rejected = |s: &str| super::repeats_the_word(&document, "examples", &example(s));
        assert!(rejected("球場は観客で埋め尽くされた。"));
        // A する verb used in a conjugated form (察する: 察して).
        {
            let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
                panic!()
            };
            v.expression = "察する".into();
            v.reading = "さっする".into();
        }
        let rejected = |s: &str| super::repeats_the_word(&document, "examples", &example(s));
        assert!(!rejected(
            "店員は客が急いでいることを察して、すぐに会計を済ませた。"
        ));
        assert!(!rejected("彼女の表情から、何かあったのだと察した。"));
        // A kana verb with a one-kana stem, conjugated (WP-24 2203 むく,
        // 2207 かする, read as 掠る and not か + する).
        for (word, sentences) in [
            ("むく", ["犬が歯をむいてうなった。", "思わず目をむいた。"]),
            (
                "かする",
                [
                    "ボールが私の肩をかすった。",
                    "車が壁をかすって、傷がついた。",
                ],
            ),
        ] {
            {
                let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
                    panic!()
                };
                v.expression = word.into();
                v.reading = word.into();
            }
            for sentence in sentences {
                assert!(
                    !super::repeats_the_word(&document, "examples", &example(sentence)),
                    "{word}: {sentence}"
                );
            }
        }
        {
            let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
                panic!()
            };
            v.expression = "むく".into();
            v.reading = "むく".into();
        }
        // Still no form of the word.
        assert!(super::repeats_the_word(
            &document,
            "examples",
            &example("リンゴの皮を切った。")
        ));
        // A word ending in its particle is followed by a noun (WP-24 2217).
        {
            let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
                panic!()
            };
            v.expression = "別の".into();
            v.reading = "べつの".into();
        }
        assert!(!super::repeats_the_word(
            &document,
            "examples",
            &example("別の方法を試してみましょう。")
        ));
        {
            let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
                panic!()
            };
            v.expression = "球".into();
            v.reading = "たま".into();
        }
        let rejected = |s: &str| super::repeats_the_word(&document, "examples", &example(s));
        assert!(!rejected("彼は野球の球を投げた。"));
        // No form of the word at all (直ちに: a sentence with たちまち).
        assert!(rejected("大雨で、たちまち水浸しになった。"));
        // Written in kana only: nothing to judge.
        assert!(!rejected("たまを投げた。"));
        // A prefix is only ever written inside compounds (副社長).
        let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
            panic!()
        };
        v.expression = "副".into();
        v.reading = "ふく".into();
        v.dictionary = vec![
            serde_json::from_value(serde_json::json!({
                "provider": "jisho", "source_url": "https://jisho.org/search/副",
                "language": "ja", "forms": ["副"], "readings": ["ふく"],
                "senses": [{"key": "1", "definitions": ["vice-"], "labels": ["Noun", "Prefix"]}]
            }))
            .unwrap(),
        ];
        assert!(!super::repeats_the_word(
            &document,
            "examples",
            &example("彼は副社長になった。")
        ));
        // A noun used as a suffix too (485: 友達同士).
        let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
            panic!()
        };
        v.expression = "同士".into();
        v.reading = "どうし".into();
        v.dictionary = vec![
            serde_json::from_value(serde_json::json!({
                "provider": "jisho", "source_url": "https://jisho.org/search/同士",
                "language": "ja", "forms": ["同士"], "readings": ["どうし"],
                "senses": [{"key": "1", "definitions": ["fellow"], "labels": ["Noun", "Noun, used as a suffix"]}]
            }))
            .unwrap(),
        ];
        assert!(!super::repeats_the_word(
            &document,
            "examples",
            &example("二人は友達同士です。")
        ));
        // An adverb goes before a kanji verb (394: 一応話せます).
        let linguist_core::LearningContent::Vocabulary(v) = &mut document.content else {
            panic!()
        };
        v.expression = "一応".into();
        v.reading = "いちおう".into();
        v.sense_key = "1".into();
        v.dictionary = vec![
            serde_json::from_value(serde_json::json!({
                "provider": "jisho", "source_url": "https://jisho.org/search/一応",
                "language": "ja", "forms": ["一応"], "readings": ["いちおう"],
                "senses": [{"key": "1", "definitions": ["more or less"], "labels": ["Noun", "Adverb (fukushi)"]}]
            }))
            .unwrap(),
        ];
        assert!(!super::repeats_the_word(
            &document,
            "examples",
            &example("私は英語が一応話せます。")
        ));
    }
}
