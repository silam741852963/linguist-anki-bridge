use linguist_dictionary::cambridge::parse_page;

fn en() -> linguist_core::Language {
    "en".to_owned().try_into().unwrap()
}
fn page(word: &str, html: &str) -> linguist_dictionary::DictionaryPage {
    parse_page(word, &en(), html.as_bytes(), 10 << 20, 100).unwrap()
}

#[test]
fn american_entries_with_word_level_extras() {
    let page = page(
        "tenacious",
        include_str!("fixtures/cambridge-tenacious.html"),
    );
    // The American entry, then the British sense it lacks.
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.entries[1].metadata["dictionary"], ["cald4"]);
    assert_eq!(
        page.entries[1].senses[0].definitions,
        ["holding tightly onto something, or keeping an opinion in a determined way"]
    );
    let entry = &page.entries[0];
    assert_eq!(entry.metadata["dictionary"], ["cacd"]);
    assert_eq!(entry.forms, ["tenacious"]);
    assert_eq!(
        entry.senses[0].definitions,
        ["unwilling to accept defeat or stop doing or having something"]
    );
    assert_eq!(entry.senses[0].labels[0], "adjective");
    assert!(
        entry.senses[0].examples[0]
            .sentence
            .starts_with("Seles is a tenacious opponent")
    );
    assert_eq!(entry.metadata["ipa_us"], ["təˈneɪ·ʃəs"]);
    assert!(entry.metadata["audio_us"][0].ends_with("/us_pron/t/ten/tenac/tenacious.mp3"));
    assert!(entry.metadata["synonyms"].contains(&"dogged".to_string()));
    assert_eq!(entry.metadata["smart_vocabulary_topic"], ["Strong-willed"]);
    assert!(entry.metadata["smart_vocabulary"].len() > 5);
    assert!(entry.related_entries.contains(&"tenaciously".to_string()));
    assert!(
        entry
            .related_entries
            .contains(&"tenacity (noun)".to_string())
    );
    assert_eq!(page.exact_matches, [0, 1]);
}

#[test]
fn several_parts_of_speech_and_dictionary_illustrations() {
    let record = page("record", include_str!("fixtures/cambridge-record.html"));
    let parts: Vec<_> = record
        .entries
        .iter()
        .map(|e| e.metadata["part_of_speech"][0].as_str())
        .collect();
    // American entries, then the British noun senses they lack (a police or
    // medical record, "for the record", a recorded song).
    assert_eq!(parts, ["verb", "noun", "adjective", "noun", "noun", "noun"]);
    assert!(
        record.entries[0].senses[0]
            .labels
            .contains(&"store information".to_string())
    );
    let supernova = page(
        "supernova",
        include_str!("fixtures/cambridge-supernova.html"),
    );
    assert!(record.entries.iter().all(|e| {
        e.metadata
            .get("smart_vocabulary_topic")
            .is_none_or(|t| t.len() == 1)
    }));
    assert_eq!(
        supernova.entries[0].metadata["images"],
        ["https://dictionary.cambridge.org/images/full/supern_noun_002_36712.jpg"]
    );
    // An unknown word redirects to the home page: no entries.
    assert!(
        page("zzqq", "<html><body>home</body></html>")
            .entries
            .is_empty()
    );
}

fn rendered(
    word: &str,
    html: &str,
    pick: impl Fn(&linguist_core::Sense) -> bool,
) -> std::collections::BTreeMap<String, String> {
    use linguist_core::{LearningContent, LearningDocument, records::*, render};
    let page = page(word, html);
    let mut doc = LearningDocument::from_json(include_bytes!(
        "../../../contracts/v2/fixtures/vocabulary.json"
    ))
    .unwrap();
    doc.target_language = en();
    let sense = page
        .entries
        .iter()
        .flat_map(|e| &e.senses)
        .find(|s| pick(s))
        .unwrap()
        .clone();
    if let LearningContent::Vocabulary(v) = &mut doc.content {
        v.expression = word.into();
        v.reading.clear();
        v.pronunciation = "/x/".into();
        v.sense_key = sense.key.clone();
        v.meaning = sense.definitions.join("; ");
        v.dictionary = page.entries.clone();
        v.examples.clear();
    }
    let input_digest = doc.semantic_digest().unwrap();
    doc.reviews.push(ReviewDecision {
        id: doc.id,
        issue_id: format!("DICTIONARY_SENSE_REVIEW:{}", doc.id),
        input_digest,
        actor: "reviewer".into(),
        created_at: "2026-10-08T00:00:00Z".into(),
        choice: ReviewChoice::Sense(sense.key),
    });
    render::render(&doc, &Default::default()).unwrap().fields
}

#[test]
fn meaning_shows_the_first_definition_of_each_part_of_speech() {
    let fields = rendered(
        "record",
        include_str!("fixtures/cambridge-record.html"),
        |s| s.definitions[0].starts_with("a flat"),
    );
    let meaning = &fields["Meaning"];
    // verb, noun and adjective firsts, the selected later noun sense, and
    // the three British-only noun senses.
    assert_eq!(meaning.matches("<li").count(), 7, "{meaning}");
    assert_eq!(meaning.matches("lab-selected").count(), 1);
    assert!(meaning.contains("<span class=\"lab-pos lab-pos-verb\">verb</span>"));
    assert!(meaning.contains("<span class=\"lab-pos lab-pos-adjective\">adjective</span>"));
    // WP-27: the card is a noun; the verb and adjective uses are marked.
    assert_eq!(meaning.matches("lab-other").count(), 2, "{meaning}");
    assert!(!meaning.contains("record"), "answer masked: {meaning}");
    let back = &rendered(
        "tenacious",
        include_str!("fixtures/cambridge-tenacious.html"),
        |_| true,
    )["UsageExamples"];
    for section in [
        "<h4>Synonyms</h4>",
        "dogged",
        "<h4>Word family</h4>",
        "tenacity (noun)",
        "<h4>Topic: Strong-willed</h4>",
    ] {
        assert!(back.contains(section), "missing {section}: {back}");
    }
}

#[test]
fn a_part_of_speech_missing_from_the_american_block_comes_from_another() {
    let page = page(
        "adolescent",
        include_str!("fixtures/cambridge-adolescent.html"),
    );
    let parts: Vec<_> = page
        .entries
        .iter()
        .map(|e| {
            (
                e.metadata["part_of_speech"][0].as_str(),
                e.metadata["dictionary"][0].as_str(),
            )
        })
        .collect();
    assert_eq!(parts[0], ("adjective", "cacd"));
    assert!(parts.contains(&("noun", "cald4")), "{parts:?}");
    // The British "being or relating to an adolescent" adds an adjective sense.
    assert!(parts.contains(&("adjective", "cald4")), "{parts:?}");
    assert_eq!(parts.len(), 3, "{parts:?}");
}

#[test]
fn register_labels_inside_a_definition_are_labels_not_its_first_word() {
    let html = include_str!("fixtures/cambridge-tenacious.html").replacen(
        r#"<div class="def ddef_d db"><a class="query" href="https://dictionary.cambridge.org/dictionary/english/unwilling""#,
        r#"<div class="def ddef_d db"><span class="lab dlab"><span class="usage dusage">infml</span><span class="usage dusage">disapproving</span></span> <a class="query" href="https://dictionary.cambridge.org/dictionary/english/unwilling""#,
        1,
    );
    let page = page("tenacious", &html);
    let sense = &page.entries[0].senses[0];
    assert_eq!(
        sense.definitions,
        ["unwilling to accept defeat or stop doing or having something"]
    );
    assert!(
        sense.labels.contains(&"infml".to_string()),
        "{:?}",
        sense.labels
    );
    assert!(sense.labels.contains(&"disapproving".to_string()));
}

#[test]
fn idioms_and_phrasal_verbs_are_entries() {
    let idiom = page(
        "be pressed for time",
        include_str!("fixtures/cambridge-be-pressed-for-time.html"),
    );
    assert_eq!(idiom.entries.len(), 1);
    let entry = &idiom.entries[0];
    assert_eq!(entry.forms, ["be pressed for time"]);
    assert_eq!(entry.metadata["part_of_speech"], ["idiom"]);
    assert_eq!(entry.senses[0].definitions, ["to be in a hurry"]);
    assert!(
        entry.senses[0].examples[0]
            .sentence
            .ends_with("but I'm pressed for time.")
    );
    assert_eq!(idiom.exact_matches, [0]);
    // The search request; the source is the entry the search landed on.
    assert!(
        idiom
            .request_url
            .starts_with("https://dictionary.cambridge.org/search/direct/?datasetsearch=english&q=be+pressed+for+time")
    );
    assert_eq!(
        entry.source_url,
        "https://dictionary.cambridge.org/dictionary/english/be-pressed-for-time"
    );
    let phrasal = page(
        "go back on something",
        include_str!("fixtures/cambridge-go-back-on.html"),
    );
    let entry = &phrasal.entries[0];
    assert_eq!(entry.forms, ["go back on something"]);
    assert_eq!(entry.metadata["part_of_speech"], ["phrasal verb"]);
    assert_eq!(
        entry.senses[0].definitions,
        ["to fail to keep a promise, or to change a decision or agreement"]
    );
    assert_eq!(
        entry.source_url,
        "https://dictionary.cambridge.org/dictionary/english/go-back-on"
    );
    // Its header pronounces "go" alone, which is no cue for the phrase.
    assert!(!entry.metadata.contains_key("audio_us"));
    assert!(!entry.metadata.contains_key("ipa_us"));
}

#[test]
fn the_cefr_level_of_a_sense_is_a_label() {
    let record = page("record", include_str!("fixtures/cambridge-record.html"));
    let levels: Vec<&String> = record
        .entries
        .iter()
        .flat_map(|e| &e.senses)
        .flat_map(|s| &s.labels)
        .filter(|l| matches!(l.as_str(), "A1" | "A2" | "B1" | "B2" | "C1" | "C2"))
        .collect();
    assert!(!levels.is_empty());
    let adolescent = page(
        "adolescent",
        include_str!("fixtures/cambridge-adolescent.html"),
    );
    // The noun's level reaches its entry as the lowest level of its part of
    // speech, even where another block words the definition differently.
    let noun = adolescent
        .entries
        .iter()
        .find(|e| e.metadata["part_of_speech"] == ["noun"])
        .unwrap();
    assert_eq!(noun.metadata["cefr"], ["C2"]);
}

#[test]
fn irregular_inflections_are_entry_metadata() {
    let supernova = page(
        "supernova",
        include_str!("fixtures/cambridge-supernova.html"),
    );
    assert!(
        supernova.entries[0].metadata["irregular_forms"].contains(&"supernovae".to_owned()),
        "{:?}",
        supernova.entries[0].metadata
    );
    // A phrasal verb's header inflects the verb alone: no forms for the phrase.
    let phrase = page(
        "go back on",
        include_str!("fixtures/cambridge-go-back-on.html"),
    );
    assert!(!phrase.entries[0].metadata.contains_key("irregular_forms"));
}

#[test]
fn british_senses_the_american_block_lacks_are_added() {
    // WP-24 1664: the note's sense of trunk ("the main part of a blood vessel
    // or nerve") is only in the British block.
    let trunk = page("trunk", include_str!("fixtures/cambridge-trunk.html"));
    let british: Vec<_> = trunk
        .entries
        .iter()
        .filter(|e| e.metadata["dictionary"] == ["cald4"])
        .map(|e| {
            assert_eq!(e.senses.len(), 1, "one entry per added sense");
            e.senses[0].definitions[0].as_str()
        })
        .collect();
    assert_eq!(british[0], "the main part of a blood vessel or nerve");
    // The British wording of a sense the American block has is left out
    // (tree, body, elephant's nose, car, and the case "often when travelling").
    for reworded in ["tree", "body", "elephant", "car", "container"] {
        assert!(
            !british.iter().any(|d| d.contains(reworded)),
            "{reworded} repeated: {british:?}"
        );
    }
    assert!(british.len() <= 3, "{british:?}");
    let meaning = &rendered(
        "trunk",
        include_str!("fixtures/cambridge-trunk.html"),
        |s| s.definitions[0].starts_with("the thick main stem"),
    )["Meaning"];
    assert!(meaning.contains("blood vessel or nerve"), "{meaning}");
}

#[test]
fn a_definition_the_page_repeats_is_one_sense() {
    // WP-24 2848: pronoun's American block repeats "a word that is used
    // instead of a noun". Two senses under one key are ambiguous, the review
    // offered neither, and the British gender-identity sense was the only
    // choice left.
    let html = include_str!("fixtures/cambridge-tenacious.html");
    let start = html
        .find(r#"<div class="def-block ddef_block " data-wl-senseid="CACD_00018136_01">"#)
        .unwrap();
    let (mut depth, mut end, mut at) = (0i32, start, start);
    while let Some(next) = html[at..]
        .find("<div")
        .into_iter()
        .chain(html[at..].find("</div>"))
        .min()
    {
        let tag = &html[at + next..];
        depth += if tag.starts_with("</div>") { -1 } else { 1 };
        at += next + if tag.starts_with("</div>") { 6 } else { 4 };
        if depth == 0 {
            end = at;
            break;
        }
    }
    let block = &html[start..end];
    let doubled = format!("{}{block}{}", &html[..end], &html[end..]);
    let once = page("tenacious", html);
    let twice = page("tenacious", &doubled);
    let keys = |p: &linguist_dictionary::DictionaryPage| {
        p.entries
            .iter()
            .flat_map(|e| &e.senses)
            .map(|s| s.key.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keys(&twice),
        keys(&once),
        "the repeated definition is one sense"
    );
}

#[test]
fn an_example_listing_alternatives_or_glossing_itself_is_left_out() {
    // WP-24 3963: "esteem" drafted "We held them in high/low esteem (= We
    // respected them a lot/very little)." as a learner's sentence.
    let examp = r#"<div class="examp dexamp"><span class="eg deg">Seles is a tenacious <a class="query" href="https://dictionary.cambridge.org/dictionary/english/opponent" title="opponent" rel="">opponent</a> – she never gives in.</span></div>"#;
    let html = include_str!("fixtures/cambridge-tenacious.html").replacen(
        examp,
        &format!(
            r#"<div class="examp dexamp"><span class="eg deg">They held her in high/low esteem (= respected her a lot/very little).</span></div><div class="examp dexamp"><span class="eg deg">a tenacious grip (= a firm one)</span></div>{examp}"#
        ),
        1,
    );
    assert!(html.contains("high/low esteem"));
    let page = page("tenacious", &html);
    let sentences: Vec<_> = page.entries[0].senses[0]
        .examples
        .iter()
        .map(|e| e.sentence.as_str())
        .collect();
    assert_eq!(sentences.len(), 1, "{sentences:?}");
    assert!(sentences[0].starts_with("Seles is a tenacious opponent"));
}
