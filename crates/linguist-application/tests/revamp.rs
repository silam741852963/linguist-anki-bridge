use linguist_application::{mapping::*, revamp::*, source_archive::*};
use linguist_config::*;
use linguist_core::records::{EvidenceTarget, MediaOwner, MediaRole};
use linguist_core::{LearningContent, Provenance, Task, validation};
use serde_json::json;
use std::collections::BTreeMap;
fn setup(
    purpose: &str,
    values: &[(&str, &str)],
    mapping: &[(&str, &str)],
) -> (RevampCapture, Effective) {
    setup_id("123", purpose, values, mapping)
}
fn setup_id(
    note_id: &str,
    purpose: &str,
    values: &[(&str, &str)],
    mapping: &[(&str, &str)],
) -> (RevampCapture, Effective) {
    let card_id = (note_id.parse::<u64>().unwrap() + 333).to_string();
    let fields = values
        .iter()
        .enumerate()
        .map(|(index, (name, value))| ((*name).to_owned(), json!({"value":value,"order":index})))
        .collect::<BTreeMap<_, _>>();
    let note = json!({"noteId":note_id,"modelName":"Legacy","fields":fields,"cards":[card_id],"tags":["preserved"]});
    let model = linguist_application::source_archive::fixture_model_manifest(
        json!({"model":{"name":"Legacy","id":"12"},"fields":values.iter().map(|(name,_)|name).collect::<Vec<_>>(),"templates":{"Card":{"Front":"front","Back":"back"}},"css":"style"}),
    );
    let cards = json!([{"cardId":card_id,"note":note_id,"reps":5}]);
    let captured = archive_read_capture(
        &serde_json::to_vec(&note).unwrap(),
        &serde_json::to_vec(&model).unwrap(),
        &serde_json::to_vec(&cards).unwrap(),
        10000,
    )
    .unwrap();
    let mut options = ResolveOptions {
        purpose: Some(purpose.into()),
        ..Default::default()
    };
    options.flags.insert(
        format!("purposes.{purpose}.fields"),
        serde_json::to_value(
            mapping
                .iter()
                .map(|(role, name)| (role.to_string(), name.to_string()))
                .collect::<BTreeMap<_, _>>(),
        )
        .unwrap(),
    );
    options
        .flags
        .insert(format!("purposes.{purpose}.source_model"), json!("Legacy"));
    let settings = resolve(&Registry::builtin(), &ConfigFile::default(), &options).unwrap();
    let mapping =
        map_purpose_fields(&settings, purpose, "Legacy", &captured.source.fields).unwrap();
    (RevampCapture { captured, mapping }, settings)
}
#[test]
fn archive_disposition_resolves_format_review_without_rendering_invalid_bytes() {
    use linguist_core::{
        records::{MediaRole, ReviewChoice},
        review::ResolutionRequest,
    };
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Media", "<img src=\"broken.png\">")],
        &[("expression", "Word")],
    );
    let bytes = vec![1, 2, 3];
    let digest = linguist_core::canonical::asset_digest(&bytes);
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([("broken.png".into(), Some(bytes.clone()))]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-archive-review-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-archive-review".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    for code in ["SOURCE_MEDIA_CONTENT_REVIEW", "SOURCE_MEDIA_FORMAT_REVIEW"] {
        let doc = &plan.documents[0];
        let issue = doc.issues.iter().find(|i| i.code == code).unwrap();
        let evidence = doc
            .evidence
            .iter()
            .find(|e| e.field == "media_format")
            .unwrap();
        let mut request = ResolutionRequest {
            schema_version: 2,
            base_revision: plan.revision,
            base_digest: plan.approval_digest().unwrap(),
            document_id: doc.id,
            issue_id: issue.id.clone(),
            input_digest: doc.semantic_digest().unwrap(),
            actor: "source owner".into(),
            choice: ReviewChoice::SourceMediaRole {
                source_id: doc.sources[0].id,
                asset_digest: digest.clone(),
                original_filename: "broken.png".into(),
                evidence_id: evidence.id,
                role: MediaRole::Picture,
                attribution: "Retain original bytes for recovery; omit from cards".into(),
                license: None,
            },
        };
        assert!(
            linguist_application::review::resolve(&store, &plan, &request, "now".into()).is_err()
        );
        if let ReviewChoice::SourceMediaRole { role, .. } = &mut request.choice {
            *role = MediaRole::Archive;
        }
        let result =
            linguist_application::review::resolve(&store, &plan, &request, "now".into()).unwrap();
        assert!(!result.ready);
        store.publish_revision(&result.revision).unwrap();
        plan = result.revision;
    }
    assert_eq!(plan.documents[0].media[0].role, MediaRole::Archive);
    assert!(
        !validation::validate(&plan.documents[0])
            .iter()
            .any(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW"
                || i.code == "SOURCE_MEDIA_FORMAT_REVIEW")
    );
    assert_eq!(store.asset(&digest, 100000).unwrap(), bytes);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn source_audio_receipt_and_archive_role_survive_restart() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Media", "[sound:misnamed.png]")],
        &[("expression", "Word")],
    );
    let bytes = include_bytes!("fixtures/audio/tone.ogg").to_vec();
    let digest = linguist_core::canonical::asset_digest(&bytes);
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([("misnamed.png".into(), Some(bytes.clone()))]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-source-audio-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-audio-test".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = &plan.documents[0];
    assert_eq!(doc.media[0].mime, "audio/ogg");
    assert_eq!(
        doc.media[0].role,
        linguist_core::records::MediaRole::Archive
    );
    assert!(
        !doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_AUDIO_COMPLETENESS_REVIEW")
    );
    let evidence = doc
        .evidence
        .iter()
        .find(|e| e.field == "media_format")
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&evidence.claim).unwrap();
    assert_eq!(receipt["asset_digest"], digest);
    assert_eq!(receipt["inspection"]["container_extent_verified"], true);
    assert_eq!(receipt["inspection"]["stream_end_observed"], true);
    assert_eq!(store.asset(&digest, 100000).unwrap(), bytes);
    let issue = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
        .unwrap();
    let mut request = linguist_core::review::ResolutionRequest {
        schema_version: 2,
        base_revision: 1,
        base_digest: plan.approval_digest().unwrap(),
        document_id: doc.id,
        issue_id: issue.id.clone(),
        input_digest: doc.semantic_digest().unwrap(),
        actor: "recording owner".into(),
        choice: linguist_core::records::ReviewChoice::SourceMediaRole {
            source_id: doc.sources[0].id,
            asset_digest: digest.clone(),
            original_filename: "misnamed.png".into(),
            evidence_id: evidence.id,
            role: linguist_core::records::MediaRole::Audio,
            attribution: "Existing recording reviewed for reuse by its owner".into(),
            license: None,
        },
    };
    let result =
        linguist_application::review::resolve(&store, &plan, &request, "now".into()).unwrap();
    assert!(!result.ready); // Native identity/history remains unresolved.
    assert_eq!(
        result.revision.documents[0].media[0].role,
        linguist_core::records::MediaRole::Audio
    );
    assert_eq!(
        result.revision.documents[0].media[0].filename,
        format!("lab_{digest}.ogg")
    );
    assert_eq!(
        result.revision.documents[0].media[0]
            .original_filename
            .as_deref(),
        Some("misnamed.png")
    );
    assert_eq!(
        plan.documents[0].media[0].role,
        linguist_core::records::MediaRole::Archive
    );
    assert_eq!(result.revision.documents[0].archives, doc.archives);
    assert!(
        !validation::validate(&result.revision.documents[0])
            .iter()
            .any(|i| i.id == issue.id)
    );
    let mut forged = plan.clone();
    let fake = forged.documents[0]
        .evidence
        .iter_mut()
        .find(|e| e.id == evidence.id)
        .unwrap();
    let mut receipt: serde_json::Value = serde_json::from_str(&fake.claim).unwrap();
    receipt["inspection"]["sample_rate"] = json!(999);
    fake.claim = receipt.to_string();
    request.base_digest = forged.approval_digest().unwrap();
    request.input_digest = forged.documents[0].semantic_digest().unwrap();
    assert_eq!(
        linguist_application::review::resolve(&store, &forged, &request, "now".into()).unwrap_err(),
        "REVIEW_MEDIA_INSPECTION_CONFLICT"
    );
    let mut disabled = plan.clone();
    disabled
        .settings
        .values
        .insert("audio.provider".into(), json!("disabled"));
    (
        disabled.settings.semantic_fingerprint,
        disabled.settings.execution_fingerprint,
    ) = setting_fingerprints(&disabled.settings.values).unwrap();
    disabled.settings.fingerprint =
        linguist_core::canonical::digest("resolved-settings", &disabled.settings.values).unwrap();
    request.base_digest = disabled.approval_digest().unwrap();
    request.input_digest = doc.semantic_digest().unwrap();
    assert_eq!(
        linguist_application::review::resolve(&store, &disabled, &request, "now".into())
            .unwrap_err(),
        "REVIEW_MEDIA_FROZEN_POLICY_CONFLICT"
    );
    drop(store);
    let mut store = linguist_store::Store::open(&root).unwrap();
    store.publish_revision(&result.revision).unwrap();
    drop(store);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let reopened = store.revision(prepared.plan_id, 2).unwrap();
    assert_eq!(
        reopened.documents[0].media[0].role,
        linguist_core::records::MediaRole::Audio
    );
    assert_eq!(store.asset(&digest, 100000).unwrap(), bytes);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn decoded_source_image_has_digest_linked_evidence_but_remains_archive_only() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Media", "<img src=\"misnamed.mp3\">")],
        &[("expression", "Word")],
    );
    let mut output = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(2, 3))
        .write_to(&mut output, image::ImageFormat::Png)
        .unwrap();
    let bytes = output.into_inner();
    let digest = linguist_core::canonical::asset_digest(&bytes);
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([("misnamed.mp3".into(), Some(bytes.clone()))]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let document = stage_document(&capture, &settings, "english_vocab").unwrap();
    assert_eq!(document.media[0].mime, "image/png");
    assert_eq!(
        document.media[0].role,
        linguist_core::records::MediaRole::Archive
    );
    let evidence = document
        .evidence
        .iter()
        .find(|e| e.field == "media_format")
        .unwrap();
    assert_eq!(
        evidence.target,
        Some(linguist_core::records::EvidenceTarget::MediaAsset {
            digest: digest.clone(),
        })
    );
    let receipt: serde_json::Value = serde_json::from_str(&evidence.claim).unwrap();
    assert_eq!(receipt["asset_digest"], digest);
    assert_eq!(receipt["inspection"]["height"], 3);
    assert_eq!(capture.captured.assets[&digest], bytes);
    let root = std::env::temp_dir().join(format!("lab-picture-review-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-picture-review".into())]),
    )
    .unwrap();
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = &plan.documents[0];
    let request = linguist_core::review::ResolutionRequest {
        schema_version: 2,
        base_revision: 1,
        base_digest: plan.approval_digest().unwrap(),
        document_id: doc.id,
        issue_id: doc
            .issues
            .iter()
            .find(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
            .unwrap()
            .id
            .clone(),
        input_digest: doc.semantic_digest().unwrap(),
        actor: "image owner".into(),
        choice: linguist_core::records::ReviewChoice::SourceMediaRole {
            source_id: doc.sources[0].id,
            asset_digest: digest.clone(),
            original_filename: "misnamed.mp3".into(),
            evidence_id: doc
                .evidence
                .iter()
                .find(|e| e.field == "media_format")
                .unwrap()
                .id,
            role: linguist_core::records::MediaRole::Picture,
            attribution: "Image reviewed for reuse by its owner".into(),
            license: None,
        },
    };
    let resolved =
        linguist_application::review::resolve(&store, &plan, &request, "now".into()).unwrap();
    assert_eq!(
        resolved.revision.documents[0].media[0].filename,
        format!("lab_{digest}.png")
    );
    assert!(!resolved.ready);
    let mut omitted = plan.clone();
    omitted
        .settings
        .values
        .insert("images.existing_policy".into(), json!("omit_reference"));
    (
        omitted.settings.semantic_fingerprint,
        omitted.settings.execution_fingerprint,
    ) = setting_fingerprints(&omitted.settings.values).unwrap();
    omitted.settings.fingerprint =
        linguist_core::canonical::digest("resolved-settings", &omitted.settings.values).unwrap();
    let mut conflict = request;
    conflict.base_digest = omitted.approval_digest().unwrap();
    assert_eq!(
        linguist_application::review::resolve(&store, &omitted, &conflict, "now".into())
            .unwrap_err(),
        "REVIEW_MEDIA_FROZEN_POLICY_CONFLICT"
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        document
            .issues
            .iter()
            .any(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
    );
    settings
        .values
        .insert("media.allowed_image_types".into(), json!(["image/jpeg"]));
    let document = stage_document(&capture, &settings, "english_vocab").unwrap();
    assert_eq!(document.media[0].mime, "application/octet-stream");
    let evidence = document
        .evidence
        .iter()
        .find(|e| e.field == "media_format")
        .unwrap();
    assert!(evidence.ambiguous);
    let receipt: serde_json::Value = serde_json::from_str(&evidence.claim).unwrap();
    assert_eq!(receipt["asset_digest"], digest);
    assert_eq!(receipt["failure"]["code"], "IMAGE_FORMAT_DISALLOWED");
    assert!(receipt.get("inspection").is_none());
    assert!(
        document
            .issues
            .iter()
            .find(|i| i.code == "SOURCE_MEDIA_FORMAT_REVIEW")
            .unwrap()
            .message
            .contains("media.allowed_image_types")
    );
    assert!(
        document
            .issues
            .iter()
            .any(|i| i.code == "SOURCE_MEDIA_FORMAT_REVIEW")
    );
    settings
        .values
        .insert("media.max_asset_mb".into(), json!(0));
    assert!(stage_document(&capture, &settings, "english_vocab").is_err());
}

#[test]
fn plain_vocabulary_roles_become_source_candidates_with_complete_archive_and_review() {
    let (capture, settings) = setup(
        "japanese_vocab",
        &[
            ("Word", " 猫 "),
            ("Definition", "cat"),
            ("Key", "cat-animal"),
            ("Unused", "  untouched\n"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Definition"),
            ("sense_key", "Key"),
        ],
    );
    let doc = stage_document(&capture, &settings, "japanese_vocab").unwrap();
    let LearningContent::Vocabulary(v) = &doc.content else {
        panic!()
    };
    assert_eq!(v.expression, "猫");
    assert_eq!(v.meaning, "cat");
    assert_eq!(doc.requested_tasks, vec![Task::Comprehension]);
    assert_eq!(doc.sources[0].fields["Unused"], "  untouched\n");
    assert!(doc.evidence.iter().any(|e| e.field == "expression"
        && e.claim == "猫"
        && e.provenance == Provenance::Source
        && e.source_id == Some(doc.sources[0].id)));
    assert!(!validation::ready(&doc));
    assert!(
        doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW" && i.stage == "capture")
    );
}
#[test]
fn a_nondefault_target_language_sets_the_staged_document_language() {
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[("Word", "猫")],
        &[("expression", "Word")],
    );
    assert_eq!(
        stage_document(&capture, &settings, "japanese_vocab")
            .unwrap()
            .target_language
            .as_str(),
        "ja"
    );
    settings.values.insert(
        "purposes.japanese_vocab.target_language".into(),
        json!("en"),
    );
    let doc = stage_document(&capture, &settings, "japanese_vocab").unwrap();
    assert_eq!(doc.target_language.as_str(), "en");
}

#[test]
fn grammar_defaults_and_combined_rich_examples_and_language_conflicts_stay_reviewable() {
    let (capture, settings) = setup(
        "japanese_grammar",
        &[
            ("Combined", "なら explanation"),
            ("Formation", "V + なら"),
            ("Examples", "<ul><li>sentence</li></ul>"),
            ("Meaning", "<b>if</b>"),
            ("Lang", "vi"),
        ],
        &[
            ("pattern", "Combined"),
            ("use_key", "Combined"),
            ("formation", "Formation"),
            ("meaning", "Meaning"),
            ("examples", "Examples"),
            ("language", "Lang"),
        ],
    );
    let doc = stage_document(&capture, &settings, "japanese_grammar").unwrap();
    assert_eq!(doc.target_language.as_str(), "ja");
    assert_eq!(doc.explanation_language.as_str(), "vi");
    let LearningContent::Grammar(g) = &doc.content else {
        panic!()
    };
    assert!(
        g.pattern.is_empty() && g.use_key.is_empty() && g.meaning == "if" && g.examples.is_empty()
    );
    assert_eq!(g.formation, "V + なら");
    for code in [
        "SOURCE_COMBINED_FIELD_REVIEW",
        "SOURCE_HTML_TEXT_REVIEW",
        "SOURCE_EXAMPLES_SCHEMA_REVIEW",
        "SOURCE_LANGUAGE_CONFLICT",
    ] {
        assert!(doc.issues.iter().any(|i| i.code == code), "{code}");
    }
    assert_eq!(doc.sources[0].fields, capture.captured.source.fields);
}
#[test]
fn tampered_assets_fields_and_changed_model_constraints_are_rejected() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    settings
        .values
        .insert("purposes.english_vocab.source_model".into(), json!("Other"));
    assert!(stage_document(&capture, &settings, "english_vocab").is_err());
    settings.values.insert(
        "purposes.english_vocab.source_model".into(),
        json!("Legacy"),
    );
    capture
        .captured
        .source
        .fields
        .insert("Word".into(), "tampered".into());
    assert!(stage_document(&capture, &settings, "english_vocab").is_err());
    let (mut capture, settings) = setup(
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    capture
        .captured
        .assets
        .values_mut()
        .next()
        .unwrap()
        .push(b' ');
    assert!(stage_document(&capture, &settings, "english_vocab").is_err());
}

#[test]
fn published_revamp_draft_recovers_full_sources_and_remains_unbound_and_unapproved() {
    let (capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "cat"),
            ("Meaning", "a small feline"),
            ("Sense", "cat-animal"),
            ("Unused", "  preserved\n"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Meaning"),
            ("sense_key", "Sense"),
        ],
    );
    let root = std::env::temp_dir().join(format!("lab-revamp-plan-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root.to_str().unwrap()));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    assert!(!prepared.ready && !prepared.apply_eligible && !prepared.duplicate_check_performed);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    assert!(plan.binding.is_none() && plan.review_decisions.is_empty() && plan.rendered.is_empty());
    assert_eq!(plan.documents[0].id, prepared.document_id);
    assert_eq!(
        plan.documents[0].semantic_digest().unwrap(),
        prepared.input_digest
    );
    assert_eq!(
        plan.documents[0].sources[0].fields["Unused"],
        "  preserved\n"
    );
    for (digest, bytes) in &capture.captured.assets {
        assert_eq!(store.asset(digest, 100000).unwrap(), *bytes);
    }
    assert_eq!(
        plan.settings.values["storage.state_dir"],
        root.to_str().unwrap()
    );
    assert!(!validation::ready(&plan.documents[0]));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn invalid_capture_cannot_initialize_draft_state() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    let root =
        std::env::temp_dir().join(format!("lab-invalid-revamp-plan-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root.to_str().unwrap()));
    capture
        .captured
        .assets
        .remove(&capture.captured.source.model_manifest);
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    assert!(publish_capture_draft(&capture, &settings, "english_vocab", &environment).is_err());
    assert!(!root.exists());
}

#[test]
fn batch_capture_publishes_one_revision_and_recovers_every_source_asset() {
    let (first, mut settings) = setup_id(
        "124",
        "english_vocab",
        &[("Word", "dog")],
        &[("expression", "Word")],
    );
    let (second, _) = setup_id(
        "123",
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    let captures = [first, second];
    let root = std::env::temp_dir().join(format!("lab-revamp-batch-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    let results =
        publish_capture_drafts(&captures, &settings, "english_vocab", &environment).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].plan_id, results[1].plan_id);
    assert_eq!(results[0].digest, results[1].digest);
    assert_ne!(results[0].document_id, results[1].document_id);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(results[0].plan_id, 1).unwrap();
    assert_eq!(plan.documents.len(), 2);
    for (index, word) in ["dog", "cat"].iter().enumerate() {
        assert_eq!(plan.documents[index].sources[0].fields["Word"], *word);
        assert_eq!(plan.documents[index].id, results[index].document_id);
        assert!(!results[index].ready && !results[index].apply_eligible);
        for (digest, bytes) in &captures[index].captured.assets {
            assert_eq!(store.asset(digest, 100000).unwrap(), *bytes);
        }
    }
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch_limit_duplicate_or_invalid_later_source_leaves_no_state() {
    let (first, mut settings) = setup_id(
        "123",
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    let (mut second, _) = setup_id(
        "124",
        "english_vocab",
        &[("Word", "dog")],
        &[("expression", "Word")],
    );
    let root =
        std::env::temp_dir().join(format!("lab-revamp-batch-reject-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    second.captured.assets.clear();
    let captures = [first, second];
    assert!(publish_capture_drafts(&captures, &settings, "english_vocab", &environment).is_err());
    assert!(!root.exists());
    settings
        .values
        .insert("selection.max_notes".into(), json!(1));
    assert_eq!(
        publish_capture_drafts(&captures, &settings, "english_vocab", &environment).unwrap_err(),
        "REVAMP_SELECTION_LIMIT"
    );
    assert!(!root.exists());
    settings
        .values
        .insert("selection.max_notes".into(), json!(2));
    let (same, _) = setup_id(
        "123",
        "english_vocab",
        &[("Word", "duplicate")],
        &[("expression", "Word")],
    );
    assert_eq!(
        publish_capture_drafts(
            &[captures.into_iter().next().unwrap(), same],
            &settings,
            "english_vocab",
            &environment
        )
        .unwrap_err(),
        "REVAMP_SELECTION_DUPLICATE"
    );
    assert!(!root.exists());
}

#[test]
fn aggregate_capture_archive_limit_fails_before_state_creation() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    let root =
        std::env::temp_dir().join(format!("lab-revamp-batch-bytes-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings.values.insert("input.max_file_mb".into(), json!(1));
    let bytes = vec![b'x'; 1024 * 1024];
    capture
        .captured
        .assets
        .insert(linguist_core::canonical::asset_digest(&bytes), bytes);
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    assert_eq!(
        publish_capture_drafts(&[capture], &settings, "english_vocab", &environment).unwrap_err(),
        "REVAMP_BATCH_ARCHIVE_LIMIT"
    );
    assert!(!root.exists());
}

#[test]
fn invalid_query_and_purpose_fail_before_search_or_state_creation() {
    let (_, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat")],
        &[("expression", "Word")],
    );
    let root =
        std::env::temp_dir().join(format!("lab-revamp-query-reject-{}", uuid::Uuid::new_v4()));
    for (key, value) in [
        ("llm.enabled", json!(false)),
        ("dictionary.provider", json!("authored")),
        ("images.search_when_missing", json!(false)),
        ("anki.endpoint", json!("http://127.0.0.1:1")),
        ("storage.state_dir", json!(root)),
    ] {
        settings.values.insert(key.into(), value);
    }
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-home".into())]);
    let client = linguist_anki::Client::from_settings(&settings, &environment).unwrap();
    for (query, purpose, expected) in [
        (" ".to_owned(), "english_vocab", "REVAMP_QUERY_EMPTY"),
        (
            "x".repeat(settings.values["input.max_record_chars"].as_u64().unwrap() as usize + 1),
            "english_vocab",
            "REVAMP_QUERY_LIMIT",
        ),
        (
            "tag:source".to_owned(),
            "unsupported",
            "SOURCE_MAPPING_PURPOSE_UNSUPPORTED",
        ),
    ] {
        assert_eq!(
            prepare_source_selection(
                &client,
                &settings,
                purpose,
                SourceSelector::Query(query),
                &environment
            )
            .unwrap_err(),
            expected
        );
        assert!(!root.exists());
    }
    assert_eq!(
        prepare_source_selection_limited(
            &client,
            &settings,
            "english_vocab",
            SourceSelector::NoteIds(vec!["123".into()]),
            &environment,
            Some(1)
        )
        .unwrap_err(),
        "REVAMP_EXPLICIT_IDS_LIMIT_CONFLICT"
    );
    assert_eq!(
        prepare_source_selection_limited(
            &client,
            &settings,
            "english_vocab",
            SourceSelector::Query("tag:source".into()),
            &environment,
            Some(0)
        )
        .unwrap_err(),
        "REVAMP_SELECTION_LIMIT_INVALID"
    );
    assert!(!root.exists());
}

#[test]
fn html_candidates_preserve_text_boundaries_and_entities_without_scripts_or_source_rewrites() {
    let raw = "<script>invented answer</script><div>first &amp; second<br>line</div><p>next</p><img src='picture.png'>";
    let (capture, settings) = setup(
        "english_vocab",
        &[
            ("Word", "<b>cat</b>"),
            ("Meaning", raw),
            ("Reading", "[sound:cat.mp3]"),
            ("Pronunciation", "<ruby>猫<rt>ねこ</rt></ruby>"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Meaning"),
            ("reading", "Reading"),
            ("pronunciation", "Pronunciation"),
        ],
    );
    let doc = stage_document(&capture, &settings, "english_vocab").unwrap();
    let LearningContent::Vocabulary(v) = &doc.content else {
        panic!()
    };
    assert_eq!(v.expression, "cat");
    assert_eq!(v.meaning, "first & second\nline\n\nnext");
    assert!(v.reading.is_empty() && v.pronunciation.is_empty());
    assert!(
        !doc.evidence
            .iter()
            .any(|e| e.claim.contains("invented answer"))
    );
    assert_eq!(doc.sources[0].fields["Meaning"], raw);
    assert!(
        doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_HTML_TEXT_REVIEW" && i.field.as_deref() == Some("meaning"))
    );
    // A sound marker alone derives no text, so it needs no text review.
    assert!(
        !doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_HTML_TEXT_REVIEW" && i.field.as_deref() == Some("reading"))
    );
    assert!(
        doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_RICH_FIELD_REVIEW")
    );
    assert!(!validation::ready(&doc));
}

#[test]
fn explicit_example_pairs_preserve_order_repeats_and_application_assigned_source_evidence() {
    let raw = r#"[{"sentence":"猫です。","translation":"Là mèo."},{"sentence":"猫です。","translation":"Là mèo."}]"#;
    let (capture, settings) = setup(
        "japanese_grammar",
        &[("Examples", raw)],
        &[("examples", "Examples")],
    );
    let doc = stage_document(&capture, &settings, "japanese_grammar").unwrap();
    let LearningContent::Grammar(g) = &doc.content else {
        panic!()
    };
    assert_eq!(g.examples.len(), 2);
    assert_eq!(g.examples[0].sentence, "猫です。");
    assert_eq!(g.examples[0].translation, "Là mèo.");
    assert_ne!(g.examples[0].evidence_ids, g.examples[1].evidence_ids);
    for example in &g.examples {
        assert_eq!(example.provenance, Provenance::Source);
        assert!(doc.evidence.iter().any(
            |e| example.evidence_ids.contains(&e.id) && e.source_id == Some(doc.sources[0].id)
        ));
    }
    assert_eq!(doc.archives[0].original_fields["Examples"], raw);
    assert!(
        doc.issues
            .iter()
            .any(|i| i.code == "SOURCE_EXAMPLES_REVIEW")
    );
    assert!(!validation::ready(&doc));
}
#[test]
fn malformed_or_unpaired_examples_remain_archived_without_partial_acceptance() {
    for raw in [
        r#"[{"sentence":"猫","translation":""}]"#,
        r#"[{"sentence":"猫","translation":"cat","provenance":"source"}]"#,
        r#"[{"sentence":"<b>猫</b>","translation":"cat"}]"#,
        r#"[{"sentence":"猫","translation":"cat"},{"sentence":"","translation":"bad"}]"#,
    ] {
        let (capture, settings) = setup(
            "japanese_grammar",
            &[("Examples", raw)],
            &[("examples", "Examples")],
        );
        let doc = stage_document(&capture, &settings, "japanese_grammar").unwrap();
        let LearningContent::Grammar(g) = &doc.content else {
            panic!()
        };
        assert!(g.examples.is_empty());
        assert_eq!(doc.sources[0].fields["Examples"], raw);
        assert!(!doc.evidence.iter().any(|e| e.field == "examples"));
    }
    let (capture, settings) = setup(
        "english_vocab",
        &[("Examples", r#"[{"sentence":"A cat.","translation":""}]"#)],
        &[("examples", "Examples")],
    );
    let doc = stage_document(&capture, &settings, "english_vocab").unwrap();
    let LearningContent::Vocabulary(v) = &doc.content else {
        panic!()
    };
    assert_eq!(v.examples.len(), 1);
}

#[test]
fn source_content_review_is_evidence_exact_and_cannot_waive_native_history() {
    use linguist_core::{
        records::ReviewChoice,
        review::{ResolutionRequest, resolve},
    };
    let (capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "<b>cat</b>"),
            ("Meaning", "feline"),
            ("Key", "cat-animal"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Meaning"),
            ("sense_key", "Key"),
        ],
    );
    let root = std::env::temp_dir().join(format!("lab-source-review-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root.to_str().unwrap()));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-source-review".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = &plan.documents[0];
    let issue = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_HTML_TEXT_REVIEW")
        .unwrap();
    let evidence = doc
        .evidence
        .iter()
        .find(|e| e.field == "expression")
        .unwrap();
    let mut request = ResolutionRequest {
        schema_version: 2,
        base_revision: 1,
        base_digest: plan.approval_digest().unwrap(),
        document_id: doc.id,
        issue_id: issue.id.clone(),
        input_digest: doc.semantic_digest().unwrap(),
        actor: "reviewer".into(),
        choice: ReviewChoice::SourceContentVerified {
            source_id: doc.sources[0].id,
            evidence_ids: vec![evidence.id],
        },
    };
    let choices = linguist_core::review::decision_templates(doc, issue);
    assert_eq!(choices, vec![request.choice.clone()]);
    let page = linguist_application::review::inspection::page(&plan, Some(doc.id), 0, 100).unwrap();
    assert!(
        page["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["issue"]["code"] == "SOURCE_HTML_TEXT_REVIEW"
                && entry["templates"][0]["choice"]["decision"] == "source_content_verified")
    );
    assert!(page["issues"].as_array().unwrap().iter().any(|entry| {
        entry["issue"]["code"] == "SOURCE_NATIVE_HISTORY_REVIEW"
            && entry["resolution_available"] == true
            && entry["templates"] == json!([])
            && entry["resolution_command"]
                .as_str()
                .is_some_and(|c| c.contains("plans resolve-history"))
    }));
    let resolved = resolve(&plan, &request, "unix-seconds:1".into()).unwrap();
    assert!(!resolved.ready);
    assert!(
        !validation::validate(&resolved.revision.documents[0])
            .iter()
            .any(|i| i.id == issue.id)
    );
    assert!(
        validation::validate(&resolved.revision.documents[0])
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
    );
    assert_eq!(plan.documents[0].reviews.len(), 0);
    for ids in [
        vec![],
        vec![evidence.id, evidence.id],
        vec![uuid::Uuid::new_v4()],
    ] {
        request.choice = ReviewChoice::SourceContentVerified {
            source_id: doc.sources[0].id,
            evidence_ids: ids,
        };
        assert!(resolve(&plan, &request, "unix-seconds:1".into()).is_err());
    }
    request.choice = ReviewChoice::SourceContentVerified {
        source_id: doc.sources[0].id,
        evidence_ids: vec![evidence.id],
    };
    request.issue_id = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
        .unwrap()
        .id
        .clone();
    assert!(resolve(&plan, &request, "unix-seconds:1".into()).is_err());
    let mut changed = resolved.revision.documents[0].clone();
    changed.context.push_str("new context");
    assert!(
        validation::validate(&changed)
            .iter()
            .any(|i| i.code == "SOURCE_HTML_TEXT_REVIEW")
    );
    drop(store);
    let mut store = linguist_store::Store::open(&root).unwrap();
    store.publish_revision(&resolved.revision).unwrap();
    drop(store);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let restored = store.revision(prepared.plan_id, 2).unwrap();
    assert_eq!(
        restored.documents[0].reviews,
        resolved.revision.documents[0].reviews
    );
    let mut stale = restored.documents[0].clone();
    stale.context.push_str("after restart");
    assert!(
        validation::validate(&stale)
            .iter()
            .any(|i| i.code == "SOURCE_HTML_TEXT_REVIEW")
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn dictionary_enrichment_retains_source_revision_and_requires_sense_review() {
    struct Dictionary;
    impl linguist_application::DictionaryPort for Dictionary {
        fn lookup(
            &self,
            query: &str,
            target: &linguist_core::Language,
        ) -> std::result::Result<linguist_dictionary::DictionaryPage, String> {
            linguist_dictionary::wiktionary::parse_definition(query, target,
                br#"{"en":[{"language":"English","partOfSpeech":"Verb","definitions":[{"definition":"Consume food"},{"definition":"Wear away"}]}]}"#,
                1024, 10).map_err(|error| error.to_string())
        }
    }
    struct Failure;
    impl linguist_application::DictionaryPort for Failure {
        fn lookup(
            &self,
            _: &str,
            _: &linguist_core::Language,
        ) -> std::result::Result<linguist_dictionary::DictionaryPage, String> {
            Err("DICTIONARY_PROVIDER_FAILED: fixture unavailable".into())
        }
    }
    let (capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "eat"),
            ("Meaning", "My original meaning"),
            ("Private", "Keep this"),
        ],
        &[("expression", "Word"), ("meaning", "Meaning")],
    );
    let root = std::env::temp_dir().join(format!("lab-dictionary-revamp-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings
        .values
        .insert("dictionary.provider".into(), json!("wiktionary"));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-dictionary-revamp".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let base = store.revision(prepared.plan_id, 1).unwrap();
    assert!(
        linguist_application::dictionary::enrich_revision(
            &mut store,
            &base,
            Some(&Failure),
            &Default::default()
        )
        .is_err()
    );
    assert_eq!(store.latest_revision(base.id).unwrap(), 1);
    assert_eq!(store.revision(base.id, 1).unwrap(), base);
    let child = linguist_application::dictionary::enrich_revision(
        &mut store,
        &base,
        Some(&Dictionary),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(child.revision, 2);
    assert_eq!(child.parent_digest, Some(base.approval_digest().unwrap()));
    assert_eq!(child.documents[0].sources[0], base.documents[0].sources[0]);
    assert_eq!(
        child.documents[0].archives[0],
        base.documents[0].archives[0]
    );
    assert_eq!(
        child.documents[0].requested_tasks,
        base.documents[0].requested_tasks
    );
    let LearningContent::Vocabulary(vocab) = &child.documents[0].content else {
        panic!()
    };
    assert_eq!(vocab.expression, "eat");
    assert_eq!(vocab.meaning, "My original meaning");
    assert_eq!(vocab.dictionary[0].senses.len(), 2);
    assert!(
        child.documents[0]
            .issues
            .iter()
            .any(|issue| issue.code == "DICTIONARY_SENSE_REVIEW")
    );
    assert!(
        child.documents[0]
            .evidence
            .iter()
            .any(|e| e.provenance == Provenance::Source && e.claim == "My original meaning")
    );
    assert!(
        child.documents[0]
            .evidence
            .iter()
            .any(|e| e.provenance == Provenance::Dictionary
                && e.claim == "Consume food"
                && e.target
                    == Some(linguist_core::records::EvidenceTarget::DictionarySense {
                        entry_index: 0,
                        sense_index: 0,
                    }))
    );
    assert_eq!(store.revision(base.id, 1).unwrap(), base);
    assert!(
        linguist_application::dictionary::enrich_revision(
            &mut store,
            &base,
            Some(&Dictionary),
            &Default::default()
        )
        .unwrap_err()
        .contains("BASE_CONFLICT")
    );
    assert!(
        linguist_application::dictionary::enrich_revision(
            &mut store,
            &child,
            Some(&Dictionary),
            &Default::default()
        )
        .unwrap_err()
        .contains("ALREADY_ENRICHED")
    );
    drop(store);
    let reopened = linguist_store::Store::read_only(&root).unwrap();
    assert_eq!(reopened.revision(base.id, 2).unwrap(), child);
    let raw = reopened
        .asset(&child.documents[0].archives[1].asset_digests[0], 1024)
        .unwrap();
    assert!(String::from_utf8(raw).unwrap().contains("Wear away"));
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mapped_enable_fields_retain_task_candidates_without_claiming_native_mapping() {
    let (capture, settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Production", "1"), ("Spelling", "0")],
        &[
            ("expression", "Word"),
            ("enable_production", "Production"),
            ("enable_spelling", "Spelling"),
        ],
    );
    let document = stage_document(&capture, &settings, "english_vocab").unwrap();
    // Nonempty markers remain candidates; "0" is not silently treated as disabled.
    assert_eq!(
        document.requested_tasks,
        vec![Task::Comprehension, Task::Production, Task::Spelling]
    );
    assert_eq!(document.sources[0], capture.captured.source);
    assert!(
        document
            .issues
            .iter()
            .any(|i| i.code == "SOURCE_TASK_MAPPING_REVIEW"
                && i.field.as_deref() == Some("enable_spelling"))
    );
    assert!(
        document
            .issues
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
    );
    assert!(
        document
            .evidence
            .iter()
            .any(|e| e.field == "enable_spelling"
                && e.claim == "0"
                && e.provenance == Provenance::Source)
    );
    assert!(linguist_core::render::render(&document, &capture.captured.source.fields).is_err());
    // v3 fronts show fields: no text cue is requested for any task.
    assert!(
        !document
            .issues
            .iter()
            .any(|issue| issue.code == "MISSING_CUE")
    );
    let (capture, settings) = setup(
        "english_grammar",
        &[
            ("Pattern", "used to"),
            ("Application", "yes"),
            ("Cue", "Complete: I ___ walk there."),
            ("Answer", "used to"),
        ],
        &[
            ("pattern", "Pattern"),
            ("enable_application", "Application"),
            ("exercise_prompt", "Cue"),
            ("exercise_answer", "Answer"),
        ],
    );
    let document = stage_document(&capture, &settings, "english_grammar").unwrap();
    assert_eq!(
        document.requested_tasks,
        vec![Task::Recognition, Task::Application]
    );
    let LearningContent::Grammar(grammar) = &document.content else {
        panic!()
    };
    assert_eq!(grammar.exercise_prompt, "Complete: I ___ walk there.");
    assert_eq!(grammar.exercise_answer, "used to");
    let (capture, settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Production", ""), ("Spelling", "   ")],
        &[
            ("expression", "Word"),
            ("enable_production", "Production"),
            ("enable_spelling", "Spelling"),
        ],
    );
    let document = stage_document(&capture, &settings, "english_vocab").unwrap();
    assert_eq!(document.requested_tasks, vec![Task::Comprehension]);
    assert_eq!(document.archives[0].original_fields["Spelling"], "   ");
}

#[test]
fn grammar_split_records_one_anchor_and_fresh_siblings_with_recoverable_archives() {
    use linguist_application::grammar::*;
    let (capture, mut settings) = setup(
        "english_grammar",
        &[
            ("Pattern", "used to / be used to"),
            ("Meaning", "Original lesson"),
        ],
        &[("pattern", "Pattern"), ("meaning", "Meaning")],
    );
    let root = std::env::temp_dir().join(format!("lab-grammar-split-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_grammar",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-grammar-split".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let base = store.revision(prepared.plan_id, 1).unwrap();
    let original = &base.documents[0];
    let LearningContent::Grammar(grammar) = &original.content else {
        panic!()
    };
    let mut first = grammar.clone();
    first.pattern = "used to".into();
    first.use_key = "past-habit".into();
    let mut second = grammar.clone();
    second.pattern = "be used to".into();
    second.use_key = "familiarity".into();
    let mut request = SplitRequest {
        schema_version: 2,
        base_revision: 1,
        base_digest: base.approval_digest().unwrap(),
        document_id: original.id,
        input_digest: original.semantic_digest().unwrap(),
        actor: "source owner".into(),
        anchor_index: 1,
        units: vec![first.clone(), second.clone()],
    };
    request.anchor_index = 2;
    let raw = serde_json::to_vec(&request).unwrap();
    assert!(split(&mut store, &base, &request, &raw).is_err());
    assert_eq!(store.latest_revision(base.id).unwrap(), 1);
    request.anchor_index = 1;
    request.units = vec![first.clone(), first.clone()];
    let raw = serde_json::to_vec(&request).unwrap();
    assert!(
        split(&mut store, &base, &request, &raw)
            .unwrap_err()
            .contains("UNIT_INVALID")
    );
    request.units = vec![first, second];
    let saved_pattern = request.units[0].pattern.clone();
    request.units[0].pattern = "x".repeat(100001);
    let oversized = serde_json::to_vec(&request).unwrap();
    assert!(
        split(&mut store, &base, &request, &oversized)
            .unwrap_err()
            .contains("INPUT_LIMIT")
    );
    assert_eq!(store.latest_revision(base.id).unwrap(), 1);
    request.units[0].pattern = saved_pattern;
    let raw = serde_json::to_vec(&request).unwrap();
    let child = split(&mut store, &base, &request, &raw).unwrap();
    assert_eq!(child.revision, 2);
    assert_eq!(child.parent_digest, Some(base.approval_digest().unwrap()));
    assert_eq!(child.grammar_groups.len(), 1);
    let group = &child.grammar_groups[0];
    assert_eq!(group.anchor_document, original.id);
    assert_eq!(
        group.units,
        child
            .documents
            .iter()
            .map(|document| document.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(child.documents[1].id, original.id);
    assert_ne!(child.documents[0].id, original.id);
    assert!(child.binding.is_none());
    assert!(child.rendered.is_empty());
    for document in &child.documents {
        assert_eq!(document.sources[0], original.sources[0]);
        assert_eq!(document.archives[0], original.archives[0]);
        assert!(
            document
                .issues
                .iter()
                .any(|issue| issue.code == "GRAMMAR_SPLIT_NATIVE_REVIEW")
        );
        assert!(document.reviews.is_empty());
    }
    assert_eq!(
        store.asset(&group.request_asset_digest, 100000).unwrap(),
        raw
    );
    let mut forged = child.clone();
    forged.grammar_groups[0].anchor_document = uuid::Uuid::new_v4();
    assert!(forged.approval_digest().is_err());
    let mut forged = child.clone();
    forged.grammar_groups[0].units[0] = forged.grammar_groups[0].units[1];
    assert!(forged.approval_digest().is_err());
    let mut changed = child.clone();
    changed.grammar_groups[0].actor = "another reviewer".into();
    assert!(changed.approval_digest().is_err());
    assert!(
        split(&mut store, &base, &request, &raw)
            .unwrap_err()
            .contains("BASE_CONFLICT")
    );
    drop(store);
    let store = linguist_store::Store::read_only(&root).unwrap();
    assert_eq!(store.revision(base.id, 1).unwrap(), base);
    assert_eq!(store.revision(base.id, 2).unwrap(), child);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn revamp_enrichment_child_preserves_source_tasks_cards_and_parent() {
    use linguist_application::vocab::{KanjiPort, Providers, enrich_revision, requested};
    struct Kanji;
    impl KanjiPort for Kanji {
        fn lookup(
            &self,
            character: char,
        ) -> std::result::Result<Option<linguist_dictionary::kanji::KanjiEntry>, String> {
            let raw = format!("<h1>{character}</h1>").into_bytes();
            Ok(Some(linguist_dictionary::kanji::KanjiEntry {
                character: character.to_string(),
                meanings: vec!["eat".into()],
                kun_readings: vec![],
                on_readings: vec!["ショク".into()],
                strokes: None,
                radical: None,
                parts: vec![],
                grade: None,
                jlpt: None,
                frequency: None,
                schema: linguist_dictionary::kanji::SCHEMA,
                source_url: "https://jisho.org/search/x".into(),
                raw_digest: String::new(),
                fetched_at: 1,
                from_cache: false,
                raw_bytes: raw,
            }))
        }
    }
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "食べる"),
            ("Meaning", "to eat"),
            ("Reading", "たべる"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Meaning"),
            ("reading", "Reading"),
        ],
    );
    let root = std::env::temp_dir().join(format!("lab-revamp-enrich-{}", uuid::Uuid::new_v4()));
    for (key, value) in [
        ("storage.state_dir", json!(root)),
        ("kanji.enabled", json!(true)),
        ("images.search_when_missing", json!(false)),
        ("audio.provider", json!("preserve")),
    ] {
        settings.values.insert(key.into(), value);
    }
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-revamp-enrich".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "japanese_vocab", &environment).unwrap();
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let base = store.revision(prepared.plan_id, 1).unwrap();
    assert!(requested(&settings, &base));
    let child = enrich_revision(
        &mut store,
        &base,
        &environment,
        Providers {
            kanji: Some(&Kanji),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(child.revision, 2);
    assert_eq!(
        child.parent_digest.as_deref(),
        Some(prepared.digest.as_str())
    );
    let (before, after) = (&base.documents[0], &child.documents[0]);
    assert_eq!(after.requested_tasks, before.requested_tasks);
    assert_eq!(after.task_maps, before.task_maps);
    assert_eq!(after.sources[0], before.sources[0]);
    assert_eq!(after.sources[0].cards, before.sources[0].cards);
    let LearningContent::Vocabulary(vocab) = &after.content else {
        panic!()
    };
    assert!(vocab.kanji.is_empty());
    assert_eq!(vocab.kanji_details[0].character, "食");
    assert_eq!(vocab.kanji_details[0].meanings[0], "eat");
    assert_eq!(vocab.meaning, "to eat");
    // The source-only parent remains intact and the enrichment ran once.
    assert_eq!(store.revision(prepared.plan_id, 1).unwrap(), base);
    let mut frozen = settings.clone();
    frozen.values = child.settings.values.clone();
    assert!(!requested(&frozen, &child));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

/// Companion `note_evidence` shaped like `inspection.py` for the fixture note.
fn note_evidence(
    doc: &linguist_core::LearningDocument,
    field_order: &[&str],
    reviews: usize,
) -> serde_json::Value {
    let source = &doc.sources[0];
    let note_id = source.location.strip_prefix("anki_note:").unwrap();
    let card_id = (note_id.parse::<u64>().unwrap() + 333).to_string();
    let rows: Vec<_> = (0..reviews)
        .map(|i| {
            json!({"id": 1700000000000u64 + i as u64, "card_id": card_id, "usn": -1,
                        "ease": 3, "interval": 1, "previous_interval": 0, "factor": 2500,
                        "time": 1000, "type": 1})
        })
        .collect();
    json!({
        "schema_version": 1, "note_id": note_id,
        "note": {"guid": "g", "model_id": "12", "fields": source.fields, "tags": source.tags},
        "model": {"id": "12", "name": "Legacy",
                  "fields": field_order,
                  "templates": [{"ordinal": 0, "name": "Card", "front": "front", "back": "back"}],
                  "css": "style"},
        "cards": [{"id": card_id, "ordinal": 0, "deck_id": "1", "original_deck_id": "0",
                   "repetitions": reviews, "reviews": rows}],
        "repeated_reads_matched": true, "review_rows_untruncated": true,
    })
}

#[test]
fn native_history_evidence_resolves_review_and_maps_every_card() {
    use linguist_core::{records::ReviewChoice, review::resolve};
    let (capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "cat"),
            ("Meaning", "feline"),
            ("Key", "cat-animal"),
        ],
        &[
            ("expression", "Word"),
            ("meaning", "Meaning"),
            ("sense_key", "Key"),
        ],
    );
    let root = std::env::temp_dir().join(format!("lab-native-history-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root.to_str().unwrap()));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-native-history".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = plan.documents[0].clone();
    let mut evidence = note_evidence(&doc, &["Word", "Meaning", "Key"], 2);
    // An unmapped card ordinal is refused: no card or history is dropped.
    let error = native_history_request(
        &plan,
        doc.id,
        &evidence,
        &[(1, Task::Comprehension)],
        "reviewer",
    )
    .unwrap_err();
    assert!(error.starts_with("NATIVE_HISTORY_CARD_UNMAPPED"), "{error}");
    // A live note that changed since capture is refused.
    let mut drifted = evidence.clone();
    drifted["note"]["fields"]["Meaning"] = json!("changed");
    let error = native_history_request(
        &plan,
        doc.id,
        &drifted,
        &[(0, Task::Comprehension)],
        "reviewer",
    )
    .unwrap_err();
    assert!(
        error.starts_with("NATIVE_HISTORY_SOURCE_CONFLICT"),
        "{error}"
    );
    let request = native_history_request(
        &plan,
        doc.id,
        &evidence,
        &[(0, Task::Comprehension)],
        "reviewer",
    )
    .unwrap();
    let ReviewChoice::NativeHistory {
        cards, task_map, ..
    } = &request.choice
    else {
        panic!("{:?}", request.choice)
    };
    assert_eq!(cards[0].review_count, 2);
    assert_eq!(cards[0].repetitions, 2);
    assert_eq!(task_map.entries[0].target_ordinal, 0);
    let resolved = resolve(&plan, &request, "unix-seconds:1".into()).unwrap();
    let after = &resolved.revision.documents[0];
    assert_eq!(after.task_maps, vec![task_map.clone()]);
    assert!(
        !validation::validate(after)
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
    );
    // Tampered evidence no longer resolves the issue.
    let mut tampered = after.clone();
    if let ReviewChoice::NativeHistory { cards, .. } = &mut tampered.reviews[0].choice {
        cards[0].review_count = 0;
    }
    assert!(
        validation::validate(&tampered)
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
    );
    // A task the plan does not request cannot be mapped.
    evidence["cards"][0]["ordinal"] = json!(0);
    assert!(
        native_history_request(
            &plan,
            doc.id,
            &evidence,
            &[(0, Task::Recognition)],
            "reviewer"
        )
        .is_err()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unmapped_legacy_field_is_dropped_by_a_typed_decision_and_stays_archived() {
    use linguist_core::{records::ReviewChoice, review::ResolutionRequest};
    let (capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Cue", "Say the animal")],
        &[("expression", "Word")],
    );
    let root = std::env::temp_dir().join(format!("lab-drop-field-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-drop-field".into())]),
    )
    .unwrap();
    let store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = &plan.documents[0];
    let issue = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_UNMAPPED_FIELD_REVIEW")
        .unwrap();
    let templates = linguist_core::review::decision_templates(doc, issue);
    let source_id = doc.sources[0].id;
    assert!(templates.contains(&ReviewChoice::SourceFieldDropped {
        source_id,
        field: "Cue".into()
    }));
    let mut request = ResolutionRequest {
        schema_version: 2,
        base_revision: 1,
        base_digest: plan.approval_digest().unwrap(),
        document_id: doc.id,
        issue_id: issue.id.clone(),
        input_digest: doc.semantic_digest().unwrap(),
        actor: "owner".into(),
        choice: ReviewChoice::SourceFieldDropped {
            source_id,
            field: "Word".into(),
        },
    };
    // Only the issue's own field can be dropped.
    assert!(linguist_application::review::resolve(&store, &plan, &request, "now".into()).is_err());
    request.choice = ReviewChoice::SourceFieldDropped {
        source_id,
        field: "Cue".into(),
    };
    let result =
        linguist_application::review::resolve(&store, &plan, &request, "now".into()).unwrap();
    let after = &result.revision.documents[0];
    assert!(
        !validation::validate(after)
            .iter()
            .any(|i| i.code == "SOURCE_UNMAPPED_FIELD_REVIEW"
                && i.severity != validation::Severity::Warning)
    );
    assert_eq!(after.archives[0].original_fields["Cue"], "Say the animal");
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn source_media_keep_the_order_the_fields_reference_them_in() {
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "secretary"),
            ("Media", "<img src=\"秘书.jpg\"><img src=\"book-box.jpg\">"),
        ],
        &[("expression", "Word")],
    );
    let png = |n: u8| {
        let mut bytes = Vec::new();
        image::RgbImage::from_pixel(2, 2, image::Rgb([n, 0, 0]))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    };
    assert_eq!(
        capture.captured.source.media_refs,
        ["book-box.jpg", "秘书.jpg"]
    );
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([
            ("book-box.jpg".into(), Some(png(1))),
            ("秘书.jpg".into(), Some(png(2))),
        ]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-media-order-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "english_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-media-order".into())]),
    )
    .unwrap();
    let store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let names: Vec<_> = plan.documents[0]
        .media
        .iter()
        .map(|m| m.original_filename.as_deref().unwrap_or(&m.filename))
        .collect();
    assert_eq!(names, ["秘书.jpg", "book-box.jpg"]);
}

#[test]
fn text_beside_pictures_is_dropped_by_decision_and_the_files_keep_their_review() {
    use linguist_core::{records::ReviewChoice, review::ResolutionRequest};
    let (mut capture, mut settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "既存"),
            ("Picture", "<img src=\"shot.png\">Existing"),
        ],
        &[("expression", "Word"), ("picture", "Picture")],
    );
    let mut png = Vec::new();
    image::RgbImage::from_pixel(2, 2, image::Rgb([9, 9, 9]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([("shot.png".into(), Some(png))]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-structured-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-structured".into())]),
    )
    .unwrap();
    let store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let doc = &plan.documents[0];
    let issue = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_STRUCTURED_ROLE_REVIEW")
        .unwrap();
    let source = doc.sources[0].id;
    assert_eq!(issue.source_refs, [source.to_string(), "Picture".into()]);
    let choices = linguist_core::review::decision_templates(doc, issue);
    let dropped = ReviewChoice::SourceFieldDropped {
        source_id: source,
        field: "Picture".into(),
    };
    assert!(choices.contains(&dropped), "{choices:?}");
    let request = |choice| ResolutionRequest {
        schema_version: 2,
        base_revision: plan.revision,
        base_digest: plan.approval_digest().unwrap(),
        document_id: doc.id,
        issue_id: issue.id.clone(),
        input_digest: doc.semantic_digest().unwrap(),
        actor: "reviewer".into(),
        choice,
    };
    // Another field name is refused; the named one resolves the issue.
    let wrong = ReviewChoice::SourceFieldDropped {
        source_id: source,
        field: "Word".into(),
    };
    assert!(
        linguist_application::review::resolve(&store, &plan, &request(wrong), "now".into())
            .is_err()
    );
    let resolved =
        linguist_application::review::resolve(&store, &plan, &request(dropped), "now".into())
            .unwrap();
    let left: Vec<_> = linguist_core::validation::validate(&resolved.revision.documents[0])
        .into_iter()
        .filter(|i| i.severity == linguist_core::validation::Severity::Review)
        .map(|i| i.code)
        .collect();
    assert!(
        !left.contains(&"SOURCE_STRUCTURED_ROLE_REVIEW".to_owned()),
        "{left:?}"
    );
    assert!(
        left.contains(&"SOURCE_MEDIA_CONTENT_REVIEW".to_owned()),
        "{left:?}"
    );
}

#[test]
fn a_remote_picture_reference_is_dropped_by_decision() {
    use linguist_core::records::ReviewChoice;
    let (capture, settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "人口"),
            ("Picture", "<img src=\"https://example.invalid/chart.png\">"),
        ],
        &[("expression", "Word"), ("picture", "Picture")],
    );
    let doc = stage_document(&capture, &settings, "japanese_vocab").unwrap();
    let issue = doc
        .issues
        .iter()
        .find(|i| i.code == "SOURCE_MEDIA_DISCOVERY_REVIEW")
        .unwrap();
    assert_eq!(
        linguist_core::review::decision_templates(&doc, issue),
        [ReviewChoice::SourceFieldDropped {
            source_id: doc.sources[0].id,
            field: "Picture".into(),
        }]
    );
}

#[test]
fn a_note_holding_several_words_is_detected_and_split_one_note_per_word() {
    use linguist_application::vocab_split;
    let (mut capture, mut settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "私<div>僕<br></div>"),
            (
                "Pronunciation",
                "[sound:a.mp3]わたし<div>[sound:b.mp3]ぼく</div>",
            ),
            ("Picture", "<img src=\"me.png\">"),
        ],
        &[
            ("expression", "Word"),
            ("pronunciation", "Pronunciation"),
            ("picture", "Picture"),
        ],
    );
    let mut png = Vec::new();
    image::RgbImage::from_pixel(2, 2, image::Rgb([5, 5, 5]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([
            ("a.mp3".into(), Some(b"ID3a".to_vec())),
            ("b.mp3".into(), Some(b"ID3b".to_vec())),
            ("me.png".into(), Some(png)),
        ]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-vocab-split-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-vocab-split".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    // 384: the original was enriched before the split, with a kanji stroke
    // and dictionary evidence the units' empty content no longer has.
    {
        let doc = &mut plan.documents[0];
        let mut stroke = doc.media[0].clone();
        stroke.role = MediaRole::KanjiStroke;
        stroke.mime = "image/gif".into();
        stroke.digest = store.publish_asset(b"GIF89a", 1024).unwrap();
        stroke.size_bytes = 6;
        stroke.original_filename = Some("79c1.gif".into());
        stroke.owner = MediaOwner::App;
        doc.media.push(stroke.clone());
        let mut evidence = doc.evidence[0].clone();
        evidence.id = uuid::Uuid::new_v4();
        evidence.target = Some(EvidenceTarget::MediaAsset {
            digest: stroke.digest.clone(),
        });
        evidence.source_id = stroke.source_id;
        doc.evidence.push(evidence.clone());
        evidence.id = uuid::Uuid::new_v4();
        evidence.provenance = Provenance::Dictionary;
        evidence.target = Some(EvidenceTarget::DictionarySense {
            entry_index: 0,
            sense_index: 0,
        });
        doc.evidence.push(evidence);
    }
    plan.parent_digest = Some(
        store
            .revision(prepared.plan_id, 1)
            .unwrap()
            .approval_digest()
            .unwrap(),
    );
    plan.revision = 2;
    store.publish_revision(&plan).unwrap();
    let plan = store.revision(prepared.plan_id, 2).unwrap();
    let original = plan.documents[0].clone();
    assert!(
        validation::validate(&original)
            .iter()
            .any(|i| i.code == "VOCAB_SPLIT_REQUIRED")
    );
    let mut request = vocab_split::template(&plan, original.id).unwrap();
    let units: Vec<_> = request
        .units
        .iter()
        .map(|u| {
            (
                u.expression.as_str(),
                u.pronunciation.as_str(),
                u.media.clone(),
            )
        })
        .collect();
    assert_eq!(
        units,
        [
            (
                "私",
                "わたし",
                vec!["me.png".to_owned(), "a.mp3".to_owned()]
            ),
            ("僕", "ぼく", vec!["b.mp3".to_owned()]),
        ]
    );
    // An unnamed reviewer is refused.
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    assert!(vocab_split::split(&mut store, &plan, &request, &raw).is_err());
    request.actor = "reviewer".into();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let child = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    assert_eq!(child.documents.len(), 2);
    let anchor = &child.documents[0];
    let sibling = &child.documents[1];
    assert_eq!(
        anchor.id, original.id,
        "the anchor keeps the source identity"
    );
    let LearningContent::Vocabulary(v) = &sibling.content else {
        panic!()
    };
    assert_eq!(
        (v.expression.as_str(), v.pronunciation.as_str()),
        ("僕", "ぼく")
    );
    assert!(sibling.sources.iter().all(|s| s.cards.is_empty()));
    assert!(!sibling.issues.iter().any(|i| matches!(
        i.code.as_str(),
        "SOURCE_NATIVE_HISTORY_REVIEW" | "SOURCE_TASK_MAPPING_REVIEW"
    )));
    assert!(
        anchor
            .issues
            .iter()
            .any(|i| i.code == "SOURCE_NATIVE_HISTORY_REVIEW")
    );
    assert_eq!(child.grammar_groups[0].anchor_document, original.id);
    // Each unit reviews only its own files.
    let reviewed = |d: &linguist_core::LearningDocument| -> Vec<String> {
        d.issues
            .iter()
            .filter(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
            .filter_map(|i| i.field.clone())
            .collect()
    };
    assert_eq!(reviewed(anchor), ["me.png", "a.mp3"]);
    assert_eq!(reviewed(sibling), ["b.mp3"]);
    for d in &child.documents {
        assert!(
            !validation::validate(d).iter().any(|i| matches!(
                i.code.as_str(),
                "VOCAB_SPLIT_REQUIRED" | "INVALID_MEDIA_TYPE" | "EVIDENCE_TARGET_INVALID"
            )),
            "{:?}",
            validation::validate(d)
                .iter()
                .map(|i| &i.code)
                .collect::<Vec<_>>()
        );
        assert!(!d.media.iter().any(|m| m.role == MediaRole::KanjiStroke));
    }
}

#[test]
fn one_word_with_two_readings_splits_by_reading() {
    let (capture, settings) = setup(
        "japanese_vocab",
        &[("Word", "節"), ("Pronunciation", "ふし／せつ")],
        &[("expression", "Word"), ("pronunciation", "Pronunciation")],
    );
    let doc = stage_document(&capture, &settings, "japanese_vocab").unwrap();
    assert!(
        validation::validate(&doc)
            .iter()
            .any(|i| i.code == "VOCAB_SPLIT_REQUIRED")
    );
    let plan_units = linguist_core::validation::vocabulary_units("ふし／せつ");
    assert_eq!(plan_units, ["ふし", "せつ"]);
}

#[test]
fn a_kana_sibling_leaves_out_the_spelling_task() {
    use linguist_application::vocab_split;
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "私<div>あたし</div>"),
            ("Pronunciation", "わたし<div>あたし</div>"),
        ],
        &[("expression", "Word"), ("pronunciation", "Pronunciation")],
    );
    let root = std::env::temp_dir().join(format!("lab-kana-sibling-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-kana-sibling".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    plan.documents[0].requested_tasks = vec![Task::Comprehension, Task::Spelling];
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    assert!(
        request.units[0].tasks.is_empty(),
        "the anchor keeps its cards"
    );
    assert!(request.units[1].tasks.contains(&Task::Comprehension));
    assert!(!request.units[1].tasks.contains(&Task::Spelling));
    // The anchor never takes tasks.
    request.actor = "reviewer".into();
    request.units[0].tasks = vec![Task::Comprehension];
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    request.base_digest = plan.approval_digest().unwrap();
    request.input_digest = plan.documents[0].semantic_digest().unwrap();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    assert_eq!(
        vocab_split::split(&mut store, &plan, &request, &raw).unwrap_err(),
        "VOCAB_SPLIT_UNIT_INVALID"
    );
}

/// WP-24 (3414-3416: 反面/半面, 祖父/お祖父さん): a note drafted before its
/// split had spent its drafts; every unit inherited them, was never drafted,
/// and was deferred with no examples, losing the split.
#[test]
fn split_units_start_with_no_drafts_spent() {
    use linguist_application::vocab_split;
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[("Word", "反面/半面"), ("Pronunciation", "はんめん")],
        &[("expression", "Word"), ("pronunciation", "Pronunciation")],
    );
    let root = std::env::temp_dir().join(format!("lab-split-drafts-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-split-drafts".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    let mut drafted = plan.documents[0].sources[0].clone();
    drafted.id = uuid::Uuid::new_v4();
    drafted.kind = "generated_supplement_v2".into();
    drafted.location = "generated:codex".into();
    drafted.cards.clear();
    for _ in 0..3 {
        let mut d = drafted.clone();
        d.id = uuid::Uuid::new_v4();
        plan.documents[0].sources.push(d);
    }
    // The drafted plan is the stored head the split builds on.
    plan.parent_digest = Some(
        store
            .revision(prepared.plan_id, 1)
            .unwrap()
            .approval_digest()
            .unwrap(),
    );
    plan.revision = 2;
    store.publish_revision(&plan).unwrap();
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    request.actor = "reviewer".into();
    request.units[0].pronunciation = "はんめん".into();
    request.units[1].pronunciation = "はんめん".into();
    request.base_digest = plan.approval_digest().unwrap();
    request.input_digest = plan.documents[0].semantic_digest().unwrap();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let revision = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    for document in &revision.documents {
        assert!(
            !document
                .sources
                .iter()
                .any(|s| s.kind == "generated_supplement_v2"),
            "a unit starts with no drafts spent"
        );
    }
}

/// WP-20 (味をつける, 迷惑がかかる): a unit whose word already has a note in
/// the target deck merges into that note instead of becoming a duplicate, and
/// the anchor moves to a unit that has no note yet.
#[test]
fn a_split_unit_that_already_has_a_note_merges_into_it() {
    use linguist_application::{duplicate_candidates::CandidateReader, vocab_split};
    struct Collection;
    impl CandidateReader for Collection {
        fn find_notes(&self, query: &str) -> std::result::Result<Vec<String>, String> {
            assert!(query.starts_with("deck:"), "{query}");
            Ok(if query.contains("迷惑がかかる") {
                vec!["779".into(), "777".into(), "778".into()]
            } else {
                vec![]
            })
        }
        fn notes_info(
            &self,
            ids: &[String],
        ) -> std::result::Result<Vec<serde_json::Value>, String> {
            assert_eq!(ids, ["779", "777", "778"]);
            Ok(vec![
                // A different word that only contains the text.
                json!({"noteId": 778, "modelName": "Legacy",
                       "fields": {"Word": {"value": "迷惑がかかる人"}}}),
                json!({"noteId": 777, "modelName": "Legacy",
                       "fields": {"Word": {"value": "<b>迷惑が かかる</b>"}}}),
                // The same word with another reading is another note.
                json!({"noteId": 779, "modelName": "Linguist Vocabulary v3",
                       "fields": {"Expression": {"value": "迷惑がかかる"},
                                  "Pronunciation": {"value": "[sound:x.mp3]めいわくがかかった"}}}),
            ])
        }
    }
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[
            (
                "Word",
                "迷惑がかかる<div>太陽に雲がかかる</div><div>エンジンがかかる</div>",
            ),
            (
                "Reading",
                "めいわくがかかる<div>たいようにくもがかかる</div><div>エンジンがかかる</div>",
            ),
        ],
        &[("expression", "Word"), ("pronunciation", "Reading")],
    );
    let root = std::env::temp_dir().join(format!("lab-split-merge-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings.values.insert(
        "purposes.japanese_vocab.target_deck".into(),
        json!("森の言葉"),
    );
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-split-merge".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    let mut selected = plan.clone();
    if selected.selection.is_none() {
        selected.selection = Some(linguist_core::records::SelectionReceipt {
            schema_version: 1,
            purpose: "japanese_vocab".into(),
            selector: linguist_core::records::SelectionInput::NoteIds(vec!["1".into()]),
            matched_note_ids: vec!["1".into()],
            selected_note_ids: vec!["1".into()],
            order: "note_id".into(),
            max_notes: 1,
            command_limit: None,
        });
    }
    let selection = selected.selection.clone();
    vocab_split::find_existing(&selected, &mut request, &Collection).unwrap();
    assert_eq!(request.units[0].existing_note.as_deref(), Some("777"));
    assert_eq!(request.units[1].existing_note, None);
    assert_eq!(request.anchor_index, 1, "the anchor has no note yet");
    request.actor = "reviewer".into();
    // The anchor never merges.
    let mut bad = request.clone();
    bad.anchor_index = 0;
    let raw = linguist_core::canonical::bytes(&bad).unwrap();
    assert_eq!(
        vocab_split::split(&mut store, &plan, &bad, &raw).unwrap_err(),
        "VOCAB_SPLIT_UNIT_INVALID"
    );
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let child = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    let words: Vec<_> = child
        .documents
        .iter()
        .map(|d| match &d.content {
            LearningContent::Vocabulary(v) => v.expression.clone(),
            _ => panic!(),
        })
        .collect();
    assert_eq!(words, ["太陽に雲がかかる", "エンジンがかかる"]);
    assert_eq!(child.documents[0].id, plan.documents[0].id);
    child.grammar_groups[0].validate(&child).unwrap();
    // Two words, the second already a note: the item is narrowed in place.
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[
            ("Word", "折り目をつける<div>迷惑がかかる</div>"),
            ("Reading", "おりめをつける<div>めいわくがかかる</div>"),
        ],
        &[("expression", "Word"), ("pronunciation", "Reading")],
    );
    let root = std::env::temp_dir().join(format!("lab-split-merge-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings.values.insert(
        "purposes.japanese_vocab.target_deck".into(),
        json!("森の言葉"),
    );
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-split-merge".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    let mut selected = plan.clone();
    selected.selection = selection.clone();
    vocab_split::find_existing(&selected, &mut request, &Collection).unwrap();
    assert_eq!(request.anchor_index, 0);
    assert_eq!(request.units[1].existing_note.as_deref(), Some("777"));
    request.actor = "reviewer".into();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let child = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    assert_eq!(child.documents.len(), 1);
    assert!(child.grammar_groups.is_empty());
    assert_eq!(child.documents[0].id, plan.documents[0].id);
    let LearningContent::Vocabulary(v) = &child.documents[0].content else {
        panic!()
    };
    assert_eq!(v.expression, "折り目をつける");
    // Every word already a note: the anchor keeps this note (WP-24 3943).
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[("Word", "迷惑がかかる<div>迷惑がかかる人</div>")],
        &[("expression", "Word")],
    );
    let root = std::env::temp_dir().join(format!("lab-split-merge-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings.values.insert(
        "purposes.japanese_vocab.target_deck".into(),
        json!("森の言葉"),
    );
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-split-merge".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let plan = store.revision(prepared.plan_id, 1).unwrap();
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    let mut selected = plan.clone();
    selected.selection = selection.clone();
    vocab_split::find_existing(&selected, &mut request, &Collection).unwrap();
    assert_eq!(request.anchor_index, 0);
    assert_eq!(request.units[0].existing_note, None);
    assert_eq!(request.units[1].existing_note.as_deref(), Some("778"));
    request.actor = "reviewer".into();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let child = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    assert_eq!(child.documents.len(), 1);
    let LearningContent::Vocabulary(v) = &child.documents[0].content else {
        panic!()
    };
    assert_eq!(v.expression, "迷惑がかかる");
}

#[test]
fn prepare_job_items_match_the_plan_level_revamp_stages() {
    struct Dictionary;
    impl linguist_application::DictionaryPort for Dictionary {
        fn lookup(
            &self,
            query: &str,
            target: &linguist_core::Language,
        ) -> std::result::Result<linguist_dictionary::DictionaryPage, String> {
            linguist_dictionary::wiktionary::parse_definition(query, target,
                br#"{"en":[{"language":"English","partOfSpeech":"Verb","definitions":[{"definition":"Consume food"},{"definition":"Wear away"}]}]}"#,
                1024, 10).map_err(|error| error.to_string())
        }
    }
    struct Failure;
    impl linguist_application::DictionaryPort for Failure {
        fn lookup(
            &self,
            _: &str,
            _: &linguist_core::Language,
        ) -> std::result::Result<linguist_dictionary::DictionaryPage, String> {
            Err("PROVIDER_READ_Transport".into())
        }
    }
    let (capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "eat"), ("Meaning", "My original meaning")],
        &[("expression", "Word"), ("meaning", "Meaning")],
    );
    let root = std::env::temp_dir().join(format!("lab-job-stages-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    settings
        .values
        .insert("dictionary.provider".into(), json!("wiktionary"));
    // No live picture or audio search in this test.
    settings
        .values
        .insert("images.search_when_missing".into(), json!(false));
    settings
        .values
        .insert("audio.provider".into(), json!("disabled"));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-job-stages".into())]);
    // Plan-level path, as `vocab revamp` runs it.
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let base = store.revision(prepared.plan_id, 1).unwrap();
    let child = linguist_application::dictionary::enrich_revision(
        &mut store,
        &base,
        Some(&Dictionary),
        &Default::default(),
    )
    .unwrap();
    // Job path: one staged document, every stage in the worker.
    let staged = stage_document(&capture, &settings, "english_vocab").unwrap();
    let providers = linguist_application::vocab::Providers {
        dictionary: Some(&Dictionary),
        ..Default::default()
    };
    let (document, extra) = linguist_application::jobs::prepare_document(
        staged.clone(),
        &capture.captured.assets,
        &settings,
        "english_vocab",
        &environment,
        providers,
    )
    .unwrap();
    // Identical apart from freshly minted IDs.
    assert_eq!(
        without_uuids(&serde_json::to_string(&document).unwrap()),
        without_uuids(&serde_json::to_string(&child.documents[0]).unwrap())
    );
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.code == "DICTIONARY_SENSE_REVIEW")
    );
    // The dictionary response is returned for publication before the checkpoint.
    assert!(
        extra
            .iter()
            .any(|(bytes, _)| String::from_utf8_lossy(bytes).contains("Wear away"))
    );
    // A provider failure is an error, never a silently skipped stage.
    let failed = linguist_application::jobs::prepare_document(
        staged,
        &capture.captured.assets,
        &settings,
        "english_vocab",
        &environment,
        linguist_application::vocab::Providers {
            dictionary: Some(&Failure),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(failed.contains("PROVIDER_READ_Transport"), "{failed}");
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

/// Replace every UUID with its order of first appearance.
fn without_uuids(text: &str) -> String {
    let mut seen = Vec::<String>::new();
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.len() >= 36
            && rest.is_char_boundary(36)
            && uuid::Uuid::try_parse(&rest[..36]).is_ok()
        {
            let id = rest[..36].to_owned();
            let index = seen.iter().position(|s| *s == id).unwrap_or_else(|| {
                seen.push(id);
                seen.len() - 1
            });
            out.push_str(&format!("<uuid-{index}>"));
            rest = &rest[36..];
        } else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

#[test]
fn an_image_role_survives_a_dictionary_regeneration() {
    use linguist_core::{
        records::{MediaRole, ReviewChoice},
        review::ResolutionRequest,
    };
    struct Empty;
    impl linguist_application::DictionaryPort for Empty {
        fn lookup(
            &self,
            query: &str,
            target: &linguist_core::Language,
        ) -> std::result::Result<linguist_dictionary::JishoPage, String> {
            linguist_dictionary::cambridge::parse_page(query, target, b"<html></html>", 4096, 10)
                .map_err(|e| e.to_string())
        }
    }
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[("Word", "cat"), ("Media", "<img src=\"cat.png\">")],
        &[("expression", "Word")],
    );
    let bytes = vec![1, 2, 3];
    let digest = linguist_core::canonical::asset_digest(&bytes);
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        BTreeMap::from([("cat.png".into(), Some(bytes))]),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-role-regen-{}", uuid::Uuid::new_v4()));
    for (key, value) in [
        ("storage.state_dir", json!(root)),
        ("dictionary.provider", json!("cambridge")),
        ("llm.enabled", json!(false)),
    ] {
        settings.values.insert(key.into(), value);
    }
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-role-regen".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    for code in ["SOURCE_MEDIA_CONTENT_REVIEW", "SOURCE_MEDIA_FORMAT_REVIEW"] {
        let doc = &plan.documents[0];
        let issue = doc.issues.iter().find(|i| i.code == code).unwrap();
        let evidence = doc
            .evidence
            .iter()
            .find(|e| e.field == "media_format")
            .unwrap();
        let request = ResolutionRequest {
            schema_version: 2,
            base_revision: plan.revision,
            base_digest: plan.approval_digest().unwrap(),
            document_id: doc.id,
            issue_id: issue.id.clone(),
            input_digest: doc.semantic_digest().unwrap(),
            actor: "agent".into(),
            choice: ReviewChoice::SourceMediaRole {
                source_id: doc.sources[0].id,
                asset_digest: digest.clone(),
                original_filename: "cat.png".into(),
                evidence_id: evidence.id,
                role: MediaRole::Archive,
                attribution: "A dictionary screenshot".into(),
                license: None,
            },
        };
        let result =
            linguist_application::review::resolve(&store, &plan, &request, "now".into()).unwrap();
        store.publish_revision(&result.revision).unwrap();
        plan = result.revision;
    }
    let (child, _) = linguist_application::regenerate::regenerate(
        &mut store,
        &plan,
        &plan.approval_digest().unwrap(),
        &[],
        linguist_application::regenerate::Stage::Dictionary,
        &Default::default(),
        &settings,
        &environment,
        linguist_application::vocab::Providers {
            dictionary: Some(&Empty),
            ..Default::default()
        },
    )
    .unwrap();
    // New dictionary facts leave the agent's image decisions standing.
    let doc = &child.documents[0];
    assert_eq!(doc.media[0].role, MediaRole::Archive);
    assert_eq!(doc.reviews.len(), 2);
    assert!(
        doc.reviews
            .iter()
            .all(|r| r.input_digest == doc.semantic_digest().unwrap())
    );
    assert!(
        !validation::validate(doc)
            .iter()
            .any(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW"
                || i.code == "SOURCE_MEDIA_FORMAT_REVIEW")
    );
    assert_eq!(
        child.review_decisions.len(),
        plan.review_decisions.len(),
        "the plan keeps the decisions too"
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_later_picture_decision_keeps_the_earlier_one_on_the_same_note() {
    use linguist_core::{
        records::{MediaRole, ReviewChoice},
        review::ResolutionRequest,
    };
    let (mut capture, mut settings) = setup(
        "english_vocab",
        &[
            ("Word", "cat"),
            ("Media", "<img src=\"a.png\"><img src=\"b.png\">"),
        ],
        &[("expression", "Word")],
    );
    let png = |width| {
        let mut output = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(width, 3))
            .write_to(&mut output, image::ImageFormat::Png)
            .unwrap();
        output.into_inner()
    };
    let files = BTreeMap::from([("a.png".to_owned(), png(2)), ("b.png".to_owned(), png(4))]);
    linguist_application::source_archive::media::attach_original_media(
        &mut capture.captured,
        files
            .iter()
            .map(|(name, bytes)| (name.clone(), Some(bytes.clone())))
            .collect(),
        10 * 1024 * 1024,
        10 * 1024 * 1024,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("lab-two-pictures-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let environment = BTreeMap::from([("HOME".into(), "/tmp/lab-two-pictures".into())]);
    let prepared =
        publish_capture_draft(&capture, &settings, "english_vocab", &environment).unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let mut plan = store.revision(prepared.plan_id, 1).unwrap();
    let mut decided = Vec::new();
    for (name, bytes) in &files {
        let digest = linguist_core::canonical::asset_digest(bytes);
        let doc = &plan.documents[0];
        let evidence = doc
            .evidence
            .iter()
            .find(|e| {
                e.target
                    == Some(EvidenceTarget::MediaAsset {
                        digest: digest.clone(),
                    })
            })
            .unwrap();
        // One issue per file, told apart only by id: take the one this
        // decision resolves.
        let issues: Vec<_> = doc
            .issues
            .iter()
            .filter(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
            .map(|i| i.id.clone())
            .collect();
        let mut request = ResolutionRequest {
            schema_version: 2,
            base_revision: plan.revision,
            base_digest: plan.approval_digest().unwrap(),
            document_id: doc.id,
            issue_id: String::new(),
            input_digest: doc.semantic_digest().unwrap(),
            actor: "image owner".into(),
            choice: ReviewChoice::SourceMediaRole {
                source_id: doc.sources[0].id,
                asset_digest: digest,
                original_filename: name.clone(),
                evidence_id: evidence.id,
                role: MediaRole::Picture,
                attribution: "Image reviewed for reuse by its owner".into(),
                license: None,
            },
        };
        let result = issues
            .into_iter()
            .find_map(|id| {
                request.issue_id = id;
                linguist_application::review::resolve(&store, &plan, &request, "now".into()).ok()
            })
            .unwrap();
        decided.push(result.revision.review_decisions.last().unwrap().id);
        store.publish_revision(&result.revision).unwrap();
        plan = result.revision;
    }
    let doc = &plan.documents[0];
    let current = doc.semantic_digest().unwrap();
    for id in decided {
        assert!(
            doc.reviews
                .iter()
                .any(|r| r.id == id && r.input_digest == current)
        );
        assert!(
            plan.review_decisions
                .iter()
                .any(|r| r.id == id && r.input_digest == current)
        );
    }
    assert!(
        !validation::validate(doc)
            .iter()
            .any(|i| i.code == "SOURCE_MEDIA_CONTENT_REVIEW")
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_non_breaking_space_in_a_field_is_a_space() {
    let (capture, settings) = setup(
        "english_vocab",
        &[("Word", "go back on&nbsp;something")],
        &[("expression", "Word")],
    );
    let document = stage_document(&capture, &settings, "english_vocab").unwrap();
    let LearningContent::Vocabulary(vocab) = &document.content else {
        panic!()
    };
    assert_eq!(vocab.expression, "go back on something");
}

#[test]
fn a_drill_page_is_rewritten_in_place_as_one_production_drill() {
    use linguist_application::drill::*;
    use linguist_core::{Drill, DrillChange};
    let (capture, mut settings) = setup(
        "japanese_grammar",
        &[("Pattern", "Answer"), ("Meaning", "")],
        &[("pattern", "Pattern"), ("meaning", "Meaning")],
    );
    let root = std::env::temp_dir().join(format!("lab-drill-convert-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_grammar",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-drill-convert".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let base = store.revision(prepared.plan_id, 1).unwrap();
    let original = base.documents[0].clone();
    let mut request = template(&base, original.id).unwrap();
    request.drill = Drill {
        prompt: "さっきもらった見積書について、3つ確認したいことがあるんですが。".into(),
        instruction: "Business keigo".into(),
        answers: vec![
            "先程ちょうだいした見積書につきまして、3点ほど確認させていただきたいことがあるのですが。"
                .into(),
        ],
        changes: vec![DrillChange {
            plain: "もらった".into(),
            polite: "ちょうだいした".into(),
            kind: "humble".into(),
            note: String::new(),
        }],
        translation: "About the quote I received earlier, there are three points I'd like to check."
            .into(),
        ..Default::default()
    };
    // No actor: refused before anything is published.
    let raw = serde_json::to_vec(&request).unwrap();
    assert!(
        convert(&mut store, &base, &request, &raw)
            .unwrap_err()
            .contains("INPUT_CONFLICT")
    );
    request.actor = "reviewer".into();
    request.drill.changes[0].polite = "頂戴した".into();
    let raw = serde_json::to_vec(&request).unwrap();
    assert!(
        convert(&mut store, &base, &request, &raw)
            .unwrap_err()
            .contains("DRILL_CHANGE_UNMATCHED")
    );
    assert_eq!(store.latest_revision(base.id).unwrap(), 1);
    request.drill.changes[0].polite = "ちょうだいした".into();
    let raw = serde_json::to_vec(&request).unwrap();
    let child = convert(&mut store, &base, &request, &raw).unwrap();
    assert_eq!(child.revision, 2);
    assert!(child.grammar_groups.is_empty(), "no split group");
    assert_eq!(child.documents.len(), 1);
    let document = &child.documents[0];
    assert_eq!(document.id, original.id, "the note is kept");
    assert_eq!(document.requested_tasks, [Task::Production]);
    assert!(document.task_maps.is_empty());
    let cards = |d: &linguist_core::LearningDocument| -> Vec<_> {
        d.sources.iter().flat_map(|s| s.cards.clone()).collect()
    };
    assert_eq!(cards(document).len(), cards(&original).len(), "cards kept");
    assert!(cards(document).iter().all(|c| c.task == Task::Production));
    assert_eq!(document.archives[0], original.archives[0]);
    let LearningContent::Drill(drill) = &document.content else {
        panic!("{:?}", document.content)
    };
    assert_eq!(drill.chunks.concat(), drill.answers[0]);
    assert!(drill.chunks.contains(&"ちょうだいした".to_owned()));
    assert_eq!(drill.decoys, ["もらった"]);
    assert!(
        !document
            .issues
            .iter()
            .any(|issue| issue.stage == "ocr" || issue.code.starts_with("DRILL_")),
        "{:?}",
        document.issues
    );
    // Converting it again (a drill already) from the new base is allowed.
    let again = template(&child, document.id).unwrap();
    assert_eq!(again.base_revision, 2);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

/// A note already revamped carries its old stroke GIFs as source files with
/// the digest of the stroke media the app generates: a split unit drops the
/// generated strokes but keeps the source files' format and OCR evidence,
/// so their review can still archive them (内面 ないめん/うちづら).
#[test]
fn a_split_keeps_evidence_of_source_files_that_share_a_stroke_digest() {
    use linguist_application::vocab_split;
    use linguist_core::records::{Evidence, MediaAsset, MediaRole};
    let (capture, mut settings) = setup(
        "japanese_vocab",
        &[("Word", "内面"), ("Pronunciation", "ないめん/うちづら")],
        &[("expression", "Word"), ("pronunciation", "Pronunciation")],
    );
    let root = std::env::temp_dir().join(format!("lab-split-strokes-{}", uuid::Uuid::new_v4()));
    settings
        .values
        .insert("storage.state_dir".into(), json!(root));
    let prepared = publish_capture_draft(
        &capture,
        &settings,
        "japanese_vocab",
        &BTreeMap::from([("HOME".into(), "/tmp/lab-split-strokes".into())]),
    )
    .unwrap();
    let mut store = linguist_store::Store::open(&root).unwrap();
    let first = store.revision(prepared.plan_id, 1).unwrap();
    let mut plan = first.clone();
    let stored = store
        .publish_asset(b"GIF89a stroke order", 1024 * 1024)
        .unwrap();
    let digest = stored.as_str();
    let name = format!("lab_stroke_{digest}.gif");
    let source_id = plan.documents[0].sources[0].id;
    let source: MediaAsset = serde_json::from_value(json!({
        "attribution": "User's own collection media (previous note).", "digest": digest,
        "filename": name, "license": null, "mime": "image/gif", "original_filename": name,
        "owner": "source", "role": "archive", "size_bytes": 19, "source_id": source_id}))
    .unwrap();
    let generated: MediaAsset = serde_json::from_value(json!({
        "attribution": "Stroke order animation", "digest": digest, "filename": name,
        "license": "CC-BY-SA-3.0", "mime": "image/gif", "original_filename": "5185.gif",
        "owner": "app", "role": "kanji_stroke", "size_bytes": 19, "source_id": null}))
    .unwrap();
    let evidence = |field: &str| -> Evidence {
        serde_json::from_value(json!({"ambiguous": false, "claim": "{}", "field": field,
            "id": uuid::Uuid::new_v4(), "language": "ja", "provenance": "source",
            "region_id": null, "source_id": source_id, "source_url": null,
            "target": {"digest": digest, "kind": "media_asset"}}))
        .unwrap()
    };
    let document = &mut plan.documents[0];
    document.media.extend([source, generated]);
    document.evidence.push(evidence("media_format"));
    document.evidence.push(evidence(&format!("ocr:{digest}")));
    plan.parent_digest = Some(first.approval_digest().unwrap());
    plan.revision = 2;
    store.publish_revision(&plan).unwrap();
    let mut request = vocab_split::template(&plan, plan.documents[0].id).unwrap();
    request.actor = "reviewer".into();
    request.base_digest = plan.approval_digest().unwrap();
    request.input_digest = plan.documents[0].semantic_digest().unwrap();
    let raw = linguist_core::canonical::bytes(&request).unwrap();
    let revision = vocab_split::split(&mut store, &plan, &request, &raw).unwrap();
    assert_eq!(revision.documents.len(), 2);
    for document in &revision.documents {
        assert!(
            document
                .media
                .iter()
                .all(|m| m.role != MediaRole::KanjiStroke)
        );
        let kept = |field: &str| {
            document.evidence.iter().any(|e| {
                e.field == field
                    && matches!(&e.target, Some(linguist_core::records::EvidenceTarget::MediaAsset { digest: d }) if d == digest)
            })
        };
        if document.media.iter().any(|m| m.digest == digest) {
            assert!(kept("media_format"), "format evidence of {name}");
            assert!(kept(&format!("ocr:{digest}")), "OCR evidence of {name}");
        }
    }
    assert!(
        revision
            .documents
            .iter()
            .any(|d| d.media.iter().any(|m| m.digest == digest)),
        "the source stroke file stays with a unit"
    );
}
