//! ALG-RESTORE and OP-44 over the fake native port. These tests prove
//! orchestration, conflict and journal rules only; native reverse-mapping
//! history preservation is shown separately in disposable Anki
//! (scripts/verify-native-restore.py).
mod common;
use common::*;
use linguist_application::restore::{
    DeckChoice, FieldChoice, RestoreDecision, RestoreRequest, local_preview, plan_group_rollback,
    plan_restore, restore, rollback_group,
};

const LATER: u64 = 1_200_000;

fn production(doc: &mut LearningDocument) {
    doc.requested_tasks = vec![Task::Comprehension, Task::Production];
    if let linguist_core::document::LearningContent::Vocabulary(v) = &mut doc.content {
        v.production_prompt = "Say: to consume (verb)".into();
    }
}

fn applied(s: &mut Setup, anki: &mut Anki, accept_schema: bool) -> (Uuid, Uuid) {
    let mut request = s.request();
    request.accept_schema_change = accept_schema;
    let outcome = apply_item(&mut s.store, &s.token, anki, &request).unwrap();
    assert_eq!(
        outcome.state,
        OperationState::Committed,
        "{:?}",
        outcome.issues
    );
    (outcome.operation_id.unwrap(), outcome.snapshot_id.unwrap())
}

fn decision(snapshot: Uuid, digest: &str) -> RestoreDecision {
    RestoreDecision {
        schema_version: 1,
        snapshot_id: snapshot,
        observed_state_digest: digest.into(),
        actor: "reviewer".into(),
        fields: BTreeMap::new(),
        decks: BTreeMap::new(),
        remove_unstudied_cards: vec![],
        delete_created_notes: vec![],
        accept_missing_media: vec![],
        accept_schema_change: false,
    }
}

fn request(
    snapshot: Uuid,
    decision: Option<RestoreDecision>,
    checkpoint: Uuid,
) -> RestoreRequest<'static> {
    RestoreRequest {
        apply: true,
        snapshot_id: snapshot,
        decision,
        checkpoint_id: checkpoint,
        group_id: None,
        protected_manifest_digest: "protected-v1",
        reuse_max_age_seconds: 600,
        max_package_bytes: 4 * 1024 * 1024,
        max_media_bytes: 1024 * 1024,
        now_ms: LATER + 1000,
    }
}

fn basic_model() -> ObservedModel {
    ObservedModel {
        id: BASIC_MODEL_ID,
        name: "Basic".into(),
        fields: vec!["Front".into(), "Back".into()],
        templates: vec![linguist_core::model::Template {
            name: "Card 1".into(),
            ordinal: 0,
            front: "{{Front}}".into(),
            back: "{{FrontSide}}<hr id=answer>{{Back}}".into(),
        }],
        css: ".card { color: black; }".into(),
    }
}

/// Preview, bind a decision to it, checkpoint the current note and restore.
fn restore_with(
    s: &mut Setup,
    anki: &mut Anki,
    snapshot: Uuid,
    edit: impl FnOnce(&mut RestoreDecision),
    models: &[i64],
) -> Result<linguist_application::restore::RestoreOutcome, String> {
    let plan = plan_restore(&s.store, anki, snapshot, None).unwrap();
    let mut decision = decision(snapshot, &plan.observed_state_digest);
    edit(&mut decision);
    let id = plan
        .note_id
        .or(plan.created_notes.first().map(|n| n.note_id))
        .unwrap();
    let note = anki.notes[&id].clone();
    let checkpoint = checkpoint_for_binding(s, &[&note], models, LATER, None, anki.binding.clone());
    restore(
        &mut s.store,
        &s.token,
        anki,
        &request(snapshot, Some(decision), checkpoint),
    )
}

#[test]
fn restore_after_later_study_restores_content_and_keeps_new_history() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let original = anki.notes[&10].clone();
    let (operation, snapshot) = applied(&mut s, &mut anki, false);
    let before = s.store.snapshot(snapshot).unwrap();
    // Normal study after apply: later reviews must survive restore.
    anki.study();
    let studied = anki.notes[&10].cards[0].clone();
    assert_eq!(studied.review_count, 2);
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.conflicts.is_empty() && plan.blockers.is_empty(),
        "{plan:?}"
    );
    assert!(plan.cards[0].later_reviews && plan.cards[0].retained);
    assert_eq!(plan.cards[0].deck_after, Some(HOME_DECK));
    // The original tag set comes back whole, a `lab::` tag the apply removed too.
    assert_eq!(
        plan.tags.as_ref().unwrap().restored,
        vec!["lab::connotation::neutral".to_owned(), "old".to_owned()]
    );
    let mutations = anki.mutations();
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    assert_eq!(outcome.target_state, OperationState::Restored);
    assert!(outcome.next_command.is_none());
    assert_eq!(anki.mutations(), mutations + 1);
    let note = &anki.notes[&10];
    assert_eq!(note.fields, original.fields);
    let (mut now, mut then) = (note.tags.clone(), original.tags.clone());
    now.sort();
    then.sort();
    assert_eq!(now, then);
    let card = &note.cards[0];
    assert_eq!((card.id, card.deck_id), (20, HOME_DECK));
    // Current scheduling and the later review are preserved, not rewound.
    assert_eq!(card.scheduler, studied.scheduler);
    assert_eq!(card.history_digest, studied.history_digest);
    assert_eq!(card.review_count, 2);
    let receipt = outcome.receipt.unwrap();
    assert_eq!(receipt.kept_card_ids, vec![20]);
    assert_eq!(
        s.store
            .restore_receipt(receipt.restore_operation)
            .unwrap()
            .unwrap(),
        receipt
    );
    // The original snapshot, its apply receipt and the source archive are unchanged.
    assert_eq!(
        s.store.snapshot(snapshot).unwrap().snapshot,
        before.snapshot
    );
    assert_eq!(s.store.snapshot(snapshot).unwrap().after, before.after);
    let restore_journal = s.journal(receipt.restore_operation);
    assert_ne!(restore_journal.snapshot_id, snapshot);
    let fresh = s.store.snapshot(restore_journal.snapshot_id).unwrap();
    assert_eq!(
        fresh.snapshot.originals[0].cards[0].history_digest,
        studied.history_digest
    );
    assert_eq!(s.journal(operation).state, OperationState::Restored);
    assert!(s.store.pending_journals(10).unwrap().is_empty());
    // A second restore is refused; the item can be applied again.
    let again = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
    assert!(again.starts_with("RESTORE_ALREADY_RESTORED"), "{again}");
    let items = preview(&s.store, s.plan.id, 1, &[]).unwrap();
    assert!(items[0].blockers.is_empty(), "{:?}", items[0].blockers);
}

#[test]
fn a_field_changed_back_to_its_original_value_needs_no_conflict_decision() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    anki.notes
        .get_mut(&10)
        .unwrap()
        .fields
        .insert("Meaning".into(), "to consume".into());
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        !plan
            .conflicts
            .contains(&"RESTORE_FIELD_CONFLICT:Meaning".to_owned())
    );
    let field = plan.fields.iter().find(|f| f.field == "Meaning").unwrap();
    assert!(!field.conflict);
    assert_eq!(field.restored.as_deref(), Some("to consume"));
}

#[test]
fn later_personal_edits_conflict_until_explicitly_merged() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    {
        let note = anki.notes.get_mut(&10).unwrap();
        // Edits a field apply changed, a field apply did not change, a tag
        // and the card's deck.
        note.fields
            .insert("Meaning".into(), "to eat (my note)".into());
        note.fields
            .insert("Kanji".into(), "remember the kanji".into());
        note.tags.push("mine".into());
        note.cards[0].deck_id = 777;
    }
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.conflicts
            .contains(&"RESTORE_FIELD_CONFLICT:Meaning".to_owned()),
        "{:?}",
        plan.conflicts
    );
    assert!(
        plan.conflicts
            .contains(&"RESTORE_DECK_CONFLICT:20".to_owned())
    );
    let personal = plan.fields.iter().find(|f| f.field == "Kanji").unwrap();
    assert!(!personal.conflict);
    assert_eq!(personal.restored.as_deref(), Some("remember the kanji"));
    // No global force: an undecided conflict refuses with zero effects.
    let mutations = anki.mutations();
    let refused = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap_err();
    assert!(
        refused.starts_with("RESTORE_CONFLICT_UNRESOLVED"),
        "{refused}"
    );
    assert_eq!(anki.mutations(), mutations);
    assert!(
        s.store
            .restore_operations_for(plan.target_operation)
            .unwrap()
            .is_empty()
    );
    // A decision for an older observed state is stale.
    let mut stale = decision(snapshot, &plan.observed_state_digest);
    stale.fields.insert("Meaning".into(), FieldChoice::Current);
    stale.decks.insert("20".into(), DeckChoice::Current);
    anki.notes.get_mut(&10).unwrap().tags.push("later".into());
    let note = anki.notes[&10].clone();
    let checkpoint = checkpoint_for(&mut s, &[&note], &[], LATER);
    let error = restore(
        &mut s.store,
        &s.token,
        &mut anki,
        &request(snapshot, Some(stale), checkpoint),
    )
    .unwrap_err();
    assert!(error.starts_with("RESTORE_DECISION_STALE"), "{error}");
    // Explicit reviewed merge and deck choice.
    let outcome = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| {
            d.fields.insert(
                "Meaning".into(),
                FieldChoice::Merged("to consume; to eat (my note)".into()),
            );
            d.decks.insert("20".into(), DeckChoice::Current);
        },
        &[],
    )
    .unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    let note = &anki.notes[&10];
    assert_eq!(note.fields["Meaning"], "to consume; to eat (my note)");
    assert_eq!(note.fields["Kanji"], "remember the kanji");
    assert_eq!(note.fields["Expression"], "食べる");
    let mut tags = note.tags.clone();
    tags.sort();
    assert_eq!(
        tags,
        vec!["lab::connotation::neutral", "later", "mine", "old"]
    );
    assert_eq!(note.cards[0].deck_id, 777);
}

#[test]
fn reverse_migration_blocks_when_the_original_model_manifest_has_changed() {
    let source = basic_model();
    // Capture and observed model reads use the same RI-05 projection on real template/CSS bytes.
    assert_eq!(
        model::ManifestProjection::new(
            &source.name,
            &source.fields,
            &source.templates,
            &source.css
        )
        .digest()
        .unwrap(),
        BASIC_SOURCE_DIGEST
    );
    for edit_css in [false, true] {
        let mut s = setup(Kind::Migrate);
        let mut anki = Anki::new(&s, Kind::Migrate);
        let (_, snapshot) = applied(&mut s, &mut anki, true);
        assert_eq!(
            s.store.snapshot(snapshot).unwrap().snapshot.originals[0].model_manifest,
            BASIC_SOURCE_DIGEST
        );
        anki.models.push(source.clone());
        let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        let model = anki.models.last_mut().unwrap();
        if edit_css {
            model.css.push_str("/* user edit */");
        } else {
            model.templates[0].front.push_str("<!-- user edit -->");
        }
        let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
        assert!(
            plan.blockers
                .iter()
                .any(|b| b.starts_with("RESTORE_SOURCE_MODEL_CHANGED")),
            "{:?}",
            plan.blockers
        );
        let mutations = anki.mutations();
        assert!(
            restore_with(
                &mut s,
                &mut anki,
                snapshot,
                |d| d.accept_schema_change = true,
                &[BASIC_MODEL_ID, V2_MODEL_ID]
            )
            .is_err()
        );
        assert_eq!(anki.mutations(), mutations);
    }
}

#[test]
fn reverse_migration_keeps_history_and_removes_only_reviewed_unstudied_cards() {
    let mut s = setup_with(Kind::Migrate, |doc| {
        production(doc);
    });
    let mut anki = Anki::new(&s, Kind::Migrate);
    let (operation, snapshot) = applied(&mut s, &mut anki, true);
    let note = anki.notes[&10].clone();
    assert_eq!(note.model_id, V2_MODEL_ID);
    assert_eq!(note.cards.len(), 2);
    let new_card = note.cards.iter().find(|c| c.id != 20).unwrap().id;
    anki.study();
    // The original note type must still exist; it is never recreated.
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.starts_with("RESTORE_SOURCE_MODEL_MISSING"))
    );
    anki.models.push(basic_model());
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.conflicts
            .contains(&"RESTORE_SCHEMA_CHANGE_NOT_ACCEPTED".to_owned())
    );
    assert!(
        plan.conflicts
            .contains(&format!("RESTORE_CARD_REMOVAL_REVIEW:{new_card}"))
    );
    let model = plan.model.as_ref().unwrap();
    assert_eq!(
        (model.original_model_id, model.original_name.as_str()),
        (BASIC_MODEL_ID, "Basic")
    );
    let studied = anki.notes[&10]
        .cards
        .iter()
        .find(|c| c.id == 20)
        .unwrap()
        .clone();
    let outcome = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| {
            d.accept_schema_change = true;
            d.remove_unstudied_cards = vec![new_card];
        },
        &[BASIC_MODEL_ID, V2_MODEL_ID],
    )
    .unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    let note = &anki.notes[&10];
    assert_eq!(
        (note.model_id, note.model_name.as_str()),
        (BASIC_MODEL_ID, "Basic")
    );
    assert_eq!(note.fields["Front"], "食べる");
    assert_eq!(note.cards.len(), 1);
    let card = &note.cards[0];
    assert_eq!((card.id, card.ordinal, card.deck_id), (20, 0, HOME_DECK));
    assert_eq!(card.history_digest, studied.history_digest);
    assert_eq!(card.review_count, studied.review_count);
    let receipt = outcome.receipt.unwrap();
    assert_eq!(receipt.removed_card_ids, vec![new_card]);
    assert_eq!(s.journal(operation).state, OperationState::Restored);
}

#[test]
fn reverse_mapping_refuses_studied_new_task_cards() {
    let mut s = setup_with(Kind::Migrate, |doc| {
        production(doc);
    });
    let mut anki = Anki::new(&s, Kind::Migrate);
    anki.models.push(basic_model());
    let (operation, snapshot) = applied(&mut s, &mut anki, true);
    // The user studies the card that the migration created.
    for card in &mut anki.notes.get_mut(&10).unwrap().cards {
        if card.id != 20 {
            card.review_count = 1;
            card.history_digest = "3".repeat(64);
        }
    }
    let new_card = anki.notes[&10]
        .cards
        .iter()
        .find(|c| c.id != 20)
        .unwrap()
        .id;
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.starts_with(&format!("RESTORE_STUDIED_NEW_TASK:{new_card}"))),
        "{:?}",
        plan.blockers
    );
    let mutations = anki.mutations();
    let error = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| {
            d.accept_schema_change = true;
            d.remove_unstudied_cards = vec![new_card];
        },
        &[BASIC_MODEL_ID, V2_MODEL_ID],
    )
    .unwrap_err();
    assert!(error.starts_with("RESTORE_UNSUPPORTED"), "{error}");
    assert_eq!(anki.mutations(), mutations);
    assert_eq!(s.journal(operation).state, OperationState::Committed);
}

#[test]
fn retained_card_without_reverse_mapping_and_filtered_cards_block() {
    let mut s = setup(Kind::Migrate);
    let mut anki = Anki::new(&s, Kind::Migrate);
    anki.models.push(basic_model());
    let (_, snapshot) = applied(&mut s, &mut anki, true);
    // A later template change moved the retained card to an unmapped ordinal.
    anki.notes.get_mut(&10).unwrap().cards[0].ordinal = 2;
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.starts_with("RESTORE_REVERSE_MAPPING_INCOMPATIBLE:20"))
    );
    anki.notes.get_mut(&10).unwrap().cards[0].ordinal = 0;
    anki.notes.get_mut(&10).unwrap().cards[0].original_deck_id = HOME_DECK;
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.starts_with("RESTORE_FILTERED_DECK_BLOCKS:20"))
    );
}

#[test]
fn media_is_restored_before_the_fields_that_reference_it() {
    let mut s = setup(Kind::UpdateMedia);
    let mut anki = Anki::new(&s, Kind::UpdateMedia);
    anki.put_media("orig.ogg", ORIGINAL_AUDIO);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    let archived = s.store.snapshot(snapshot).unwrap().snapshot.media;
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].filename, "orig.ogg");
    // The user deleted the original file after apply.
    anki.media.remove("orig.ogg");
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert_eq!(plan.media[0].action, "restore_archived_bytes");
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    let journal = s.journal(outcome.restore_operation.unwrap());
    assert_eq!(
        journal
            .steps
            .iter()
            .map(|s| s.action.as_str())
            .collect::<Vec<_>>(),
        ["store_media", "restore_note"]
    );
    assert_eq!(anki.media["orig.ogg"].sha256, sha256(ORIGINAL_AUDIO));
    assert_eq!(anki.notes[&10].fields["Audio"], "[sound:orig.ogg]");
}

#[test]
fn colliding_original_media_uses_a_safe_alternate_name() {
    let mut s = setup(Kind::UpdateMedia);
    let mut anki = Anki::new(&s, Kind::UpdateMedia);
    anki.put_media("orig.ogg", ORIGINAL_AUDIO);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    // Another file now uses the original name; it is never overwritten.
    anki.put_media("orig.ogg", b"OggS somebody else's audio");
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    let alternate = plan.media[0].restored_name.clone().unwrap();
    assert_eq!(plan.media[0].action, "restore_as_alternate");
    assert!(alternate.starts_with("orig-lab") && alternate.ends_with(".ogg"));
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    assert_eq!(
        anki.media["orig.ogg"].sha256,
        sha256(b"OggS somebody else's audio")
    );
    assert_eq!(anki.media[&alternate].sha256, sha256(ORIGINAL_AUDIO));
    assert_eq!(
        anki.notes[&10].fields["Audio"],
        format!("[sound:{alternate}]")
    );
}

#[test]
fn an_unrewritable_colliding_media_reference_blocks_restore_before_any_effect() {
    let mut s = setup_with(Kind::UpdateMedia, |doc| {
        doc.sources[0]
            .fields
            .insert("Audio".into(), "<img src=pic.png>".into());
        doc.archives[0]
            .original_fields
            .insert("Audio".into(), "<img src=pic.png>".into());
    });
    let mut anki = Anki::new(&s, Kind::UpdateMedia);
    anki.notes
        .get_mut(&10)
        .unwrap()
        .fields
        .insert("Audio".into(), "<img src=pic.png>".into());
    anki.put_media("pic.png", ORIGINAL_AUDIO);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    anki.put_media("pic.png", b"a different picture");
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.blockers
            .contains(&"RESTORE_MEDIA_REFERENCE_UNREWRITABLE:pic.png".to_owned()),
        "{:?}",
        plan.blockers
    );
    let mutations = anki.mutations();
    assert!(restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).is_err());
    assert_eq!(anki.mutations(), mutations);
}

#[test]
fn missing_unarchived_media_needs_explicit_acceptance() {
    let mut s = setup(Kind::UpdateMedia);
    let mut anki = Anki::new(&s, Kind::UpdateMedia);
    // The port cannot read bytes for this file, so nothing is archived.
    anki.media.insert(
        "orig.ogg".into(),
        ObservedMedia {
            filename: "orig.ogg".into(),
            sha256: sha256(ORIGINAL_AUDIO),
            size_bytes: ORIGINAL_AUDIO.len() as u64,
        },
    );
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    assert!(
        s.store
            .snapshot(snapshot)
            .unwrap()
            .snapshot
            .media
            .is_empty()
    );
    anki.media.remove("orig.ogg");
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert!(
        plan.conflicts
            .contains(&"RESTORE_MEDIA_MISSING:orig.ogg".to_owned())
    );
    let outcome = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| d.accept_missing_media = vec!["orig.ogg".into()],
        &[],
    )
    .unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    assert!(!anki.media.contains_key("orig.ogg"));
}

/// One reverse-effect crash boundary, resumed with no decision.
fn crash_case(fault: Fault, skip_media: bool) -> (Setup, Anki, Uuid, Uuid) {
    let mut s = setup(Kind::UpdateMedia);
    let mut anki = Anki::new(&s, Kind::UpdateMedia);
    anki.put_media("orig.ogg", ORIGINAL_AUDIO);
    let (operation, snapshot) = applied(&mut s, &mut anki, false);
    if !skip_media {
        anki.media.remove("orig.ogg");
    }
    anki.fault = fault;
    let result = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]);
    anki.lock = None;
    let restore_operation = match result {
        Ok(outcome) => {
            assert_ne!(outcome.state, Some(OperationState::Committed));
            if outcome.state != Some(OperationState::FailedBeforeWrite) {
                assert!(outcome.next_command.unwrap().contains("snapshots restore"));
            }
            outcome.restore_operation.unwrap()
        }
        Err(error) => {
            assert!(
                error.starts_with("APPLY_LOCAL_DURABILITY_FAILED"),
                "{error}"
            );
            assert!(error.contains("snapshots restore"), "{error}");
            s.store.restore_operations_for(operation).unwrap()[0].operation_id
        }
    };
    (s, anki, snapshot, restore_operation)
}

fn resume(
    s: &mut Setup,
    anki: &mut Anki,
    snapshot: Uuid,
) -> linguist_application::restore::RestoreOutcome {
    // A repeated restore resumes the same journal; no decision is needed.
    let checkpoint = Uuid::nil();
    restore(
        &mut s.store,
        &s.token,
        anki,
        &request(snapshot, None, checkpoint),
    )
    .unwrap()
}

#[test]
fn every_reverse_effect_crash_boundary_resumes_the_same_restore_journal() {
    // (fault, keep media present?, expected main mutations after resume)
    for (fault, skip_media) in [
        (Fault::LoseAfterEffect, false),
        (Fault::LoseBeforeEffect, false),
        (Fault::UnknownAfterEffect, true),
        (Fault::HoldLock, true),
        (Fault::Pending, true),
    ] {
        let (mut s, mut anki, snapshot, operation) = crash_case(fault, skip_media);
        let before = anki.main_mutations;
        if fault == Fault::Pending {
            // A queued native row is waited on, never re-sent.
            let waiting = resume(&mut s, &mut anki, snapshot);
            assert_eq!(waiting.state, Some(OperationState::NeedsRecovery));
            assert!(
                waiting
                    .issues
                    .iter()
                    .any(|i| i.code == "APPLY_NATIVE_PENDING")
            );
            assert_eq!(anki.main_mutations, before);
            let step = s.journal(operation).steps.last().unwrap().id;
            anki.ledger.insert(step, NativeStatus::Verified);
        }
        let outcome = resume(&mut s, &mut anki, snapshot);
        assert!(outcome.resumed);
        assert_eq!(outcome.restore_operation, Some(operation), "{fault:?}");
        assert_eq!(
            outcome.state,
            Some(OperationState::Committed),
            "{fault:?} {:?}",
            outcome.issues
        );
        assert_eq!(outcome.target_state, OperationState::Restored);
        // Only a request that never reached the ledger is re-sent, with the same UUID.
        let resent = usize::from(fault == Fault::LoseBeforeEffect);
        assert_eq!(anki.main_mutations, before + resent, "{fault:?}");
        assert_eq!(
            s.store
                .restore_operations_for(outcome.target_operation)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(anki.notes[&10].fields["Meaning"], "to consume");
        // Resuming again is a no-op.
        let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
        assert!(error.starts_with("RESTORE_ALREADY_RESTORED"), "{error}");
    }
}

#[test]
fn unknown_reverse_effect_without_evidence_stays_in_recovery() {
    let (mut s, mut anki, snapshot, operation) = crash_case(Fault::UnknownNoEffect, true);
    let outcome = resume(&mut s, &mut anki, snapshot);
    assert_eq!(outcome.restore_operation, Some(operation));
    assert_eq!(outcome.state, Some(OperationState::NeedsRecovery));
    assert_eq!(outcome.target_state, OperationState::Committed);
    assert!(
        outcome
            .issues
            .iter()
            .any(|i| i.code == "APPLY_ABSENCE_UNPROVEN")
    );
    assert!(outcome.receipt.is_none());
}

#[test]
fn rejected_reverse_effect_fails_before_write_and_allows_a_new_restore() {
    let (mut s, mut anki, snapshot, operation) = crash_case(Fault::Reject, true);
    assert_eq!(
        s.journal(operation).state,
        OperationState::FailedBeforeWrite
    );
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_ne!(outcome.restore_operation, Some(operation));
    assert_eq!(outcome.state, Some(OperationState::Committed));
}

#[test]
fn known_partial_restore_with_verified_media_can_be_superseded() {
    // Media is restored, then native refuses the note step with no effect.
    let (mut s, mut anki, snapshot, operation) = crash_case(Fault::Reject, false);
    let journal = s.journal(operation);
    assert_eq!(journal.state, OperationState::NeedsRecovery);
    assert!(
        journal
            .issues
            .iter()
            .any(|i| i.code == "APPLY_KNOWN_PARTIAL")
    );
    assert_eq!(anki.media["orig.ogg"].sha256, sha256(ORIGINAL_AUDIO));
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_ne!(outcome.restore_operation, Some(operation));
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    // The media already present is reused, not uploaded again.
    let journal = s.journal(outcome.restore_operation.unwrap());
    assert_eq!(journal.steps.len(), 1);
}

#[test]
fn crash_after_restore_receipt_or_commit_finalizes_without_new_effects() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (operation, snapshot) = applied(&mut s, &mut anki, false);
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    let restore_operation = outcome.restore_operation.unwrap();
    let receipt = outcome.receipt.unwrap();
    // Test-only tampering: drop the restore commit and the target's restored
    // event, as if the process died after the receipt was saved.
    let db = rusqlite::Connection::open(s.root.join("state").join("state.sqlite3")).unwrap();
    db.execute_batch("DROP TRIGGER journal_events_no_delete;")
        .unwrap();
    for (id, drop) in [(restore_operation, 1), (operation, 1)] {
        let head: u32 = db
            .query_row(
                "SELECT sequence FROM journal_heads WHERE operation=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "UPDATE journal_heads SET sequence=?1 WHERE operation=?2",
            rusqlite::params![head - drop, id.to_string()],
        )
        .unwrap();
        db.execute(
            "DELETE FROM journal_events WHERE operation=?1 AND sequence=?2",
            rusqlite::params![id.to_string(), head],
        )
        .unwrap();
    }
    drop(db);
    assert_eq!(
        s.journal(restore_operation).state,
        OperationState::Verifying
    );
    assert_eq!(s.journal(operation).state, OperationState::Committed);
    let mutations = anki.mutations();
    let resumed = resume(&mut s, &mut anki, snapshot);
    assert_eq!(resumed.state, Some(OperationState::Committed));
    assert_eq!(resumed.target_state, OperationState::Restored);
    assert_eq!(resumed.receipt.unwrap(), receipt);
    assert_eq!(anki.mutations(), mutations);
}

#[test]
fn unknown_apply_outcome_must_be_reconciled_before_restore() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    anki.fault = Fault::LoseAfterEffect;
    let request_apply = s.request();
    let outcome = apply_item(&mut s.store, &s.token, &mut anki, &request_apply).unwrap();
    let snapshot = outcome.snapshot_id.unwrap();
    let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
    assert!(error.starts_with("RESTORE_RECONCILE_FIRST"), "{error}");
    let local = local_preview(&s.store, snapshot).unwrap();
    assert!(
        local
            .blockers
            .contains(&"RESTORE_RECONCILE_FIRST".to_owned())
    );
}

#[test]
fn restore_requires_apply_flag_identity_variant_and_checkpoint() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    let decision = decision(snapshot, &plan.observed_state_digest);
    let note = anki.notes[&10].clone();
    let checkpoint = checkpoint_for(&mut s, &[&note], &[], LATER);
    let mutations = anki.mutations();
    let mut no_flag = request(snapshot, Some(decision.clone()), checkpoint);
    no_flag.apply = false;
    let error = restore(&mut s.store, &s.token, &mut anki, &no_flag).unwrap_err();
    assert!(error.starts_with("RESTORE_FLAG_REQUIRED"));
    let error = restore(
        &mut s.store,
        &s.token,
        &mut anki,
        &request(snapshot, None, checkpoint),
    )
    .unwrap_err();
    assert!(error.starts_with("RESTORE_DECISION_REQUIRED"));
    let mut wrong = request(snapshot, Some(decision.clone()), s.checkpoint);
    wrong.reuse_max_age_seconds = 0;
    let error = restore(&mut s.store, &s.token, &mut anki, &wrong).unwrap_err();
    assert!(error.starts_with("CHECKPOINT"), "{error}");
    anki.variants.retain(|v| v != "restore_note");
    let error = restore(
        &mut s.store,
        &s.token,
        &mut anki,
        &request(snapshot, Some(decision.clone()), checkpoint),
    )
    .unwrap_err();
    assert!(error.starts_with("CAPABILITY_UNAVAILABLE"), "{error}");
    anki.binding.lineage_id = Uuid::from_u128(99);
    let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
    assert!(error.starts_with("RESTORE_IDENTITY_MISMATCH"), "{error}");
    assert_eq!(anki.mutations(), mutations);
    // A second collection writer is rejected while the first holds the lease.
    let second = s
        .store
        .acquire_lease(&Resource::CollectionWriter(Uuid::from_u128(2)), 300);
    assert!(second.is_err());
}

#[test]
fn created_notes_are_kept_by_default_and_deleted_only_when_unchanged_and_unstudied() {
    let mut s = setup(Kind::Create);
    let mut anki = Anki::new(&s, Kind::Create);
    let (operation, snapshot) = applied(&mut s, &mut anki, false);
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert_eq!(plan.created_notes.len(), 1);
    assert_eq!(plan.created_notes[0].action, "keep");
    assert!(plan.no_change);
    let created = plan.created_notes[0].note_id;
    // Default: kept, nothing journaled.
    let kept = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert!(kept.restore_operation.is_none());
    assert_eq!(kept.kept_created_notes, vec![created]);
    assert!(anki.notes.contains_key(&created));
    // Studied: kept even when listed; removal needs manual disaster recovery.
    anki.notes.get_mut(&created).unwrap().cards[0].review_count = 1;
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    let mut listed = decision(snapshot, &plan.observed_state_digest);
    listed.delete_created_notes = vec![created];
    let plan = plan_restore(&s.store, &mut anki, snapshot, Some(&listed)).unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.starts_with("RESTORE_CREATED_NOTE_STUDIED"))
    );
    // Unstudied and unchanged: deleted with an explicit list.
    anki.notes.get_mut(&created).unwrap().cards[0].review_count = 0;
    let outcome = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| d.delete_created_notes = vec![created],
        &[],
    )
    .unwrap();
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    assert!(!anki.notes.contains_key(&created));
    assert_eq!(outcome.receipt.unwrap().deleted_note_ids, vec![created]);
    assert_eq!(s.journal(operation).state, OperationState::Restored);
}

#[test]
fn local_preview_reports_apply_changes_without_live_reads() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (operation, snapshot) = applied(&mut s, &mut anki, false);
    let local = local_preview(&s.store, snapshot).unwrap();
    assert_eq!(local.target_operation, operation);
    assert!(
        local
            .fields_changed_by_apply
            .contains(&"Meaning".to_owned())
            || !local.fields_changed_by_apply.is_empty()
    );
    assert_eq!(
        local.tags_added_by_apply,
        [
            "lab::explain::en",
            "lab::kind::vocabulary",
            "lab::lang::ja",
            "lab::pos::unknown",
            "lab::task::comprehension",
            "linguist",
        ]
    );
    assert_eq!(local.deck_moves, vec![(20, Some(HOME_DECK), TARGET_DECK)]);
    assert!(local.blockers.is_empty());
}

#[test]
fn group_rollback_previews_and_restores_each_journaled_item() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let group = Uuid::new_v4();
    let mut req = s.request();
    req.group_id = Some(group);
    let outcome = apply_item(&mut s.store, &s.token, &mut anki, &req).unwrap();
    let snapshot = outcome.snapshot_id.unwrap();
    let items = plan_group_rollback(&s.store, &mut anki, group).unwrap();
    assert_eq!(items.len(), 1);
    let plan = items[0].plan.clone().unwrap();
    let note = anki.notes[&10].clone();
    let checkpoint = checkpoint_for(&mut s, &[&note], &[], LATER);
    let mut request = request(
        snapshot,
        Some(decision(snapshot, &plan.observed_state_digest)),
        checkpoint,
    );
    request.group_id = Some(group);
    let results = rollback_group(&mut s.store, &s.token, &mut anki, group, &[request]).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].as_ref().unwrap().target_state,
        OperationState::Restored
    );
    // The restore journal carries the group but is not itself rolled back,
    // and a restored item has nothing left to reverse (WP-23): a fully
    // rolled-back group is empty.
    assert!(
        plan_group_rollback(&s.store, &mut anki, group)
            .unwrap_err()
            .starts_with("ROLLBACK_GROUP_EMPTY")
    );
    assert!(plan_group_rollback(&s.store, &mut anki, Uuid::new_v4()).is_err());
}

#[test]
fn snapshots_that_are_not_apply_operations_are_inspect_only() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (_, snapshot) = applied(&mut s, &mut anki, false);
    let outcome = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    let restore_snapshot = s.journal(outcome.restore_operation.unwrap()).snapshot_id;
    let error = plan_restore(&s.store, &mut anki, restore_snapshot, None).unwrap_err();
    assert!(error.starts_with("RESTORE_TARGET_UNSUPPORTED"), "{error}");
}

/// Put the fake collection back at its post-apply state, as a Download can.
fn replacement_case(
    kind: Kind,
) -> (
    Setup,
    Anki,
    Uuid,
    ObservedNote,
    linguist_store::restore::RestoreReceipt,
) {
    let mut s = setup(kind);
    let mut anki = Anki::new(&s, kind);
    let (_, snapshot) = applied(&mut s, &mut anki, kind == Kind::Migrate);
    if kind == Kind::Migrate {
        anki.models.push(basic_model());
    }
    let note = anki.notes.values().next().unwrap().clone();
    let receipt = restore_with(
        &mut s,
        &mut anki,
        snapshot,
        |d| {
            d.accept_schema_change = kind == Kind::Migrate;
            if kind == Kind::Create {
                d.delete_created_notes = vec![note.id];
            }
        },
        if kind == Kind::Migrate {
            &[BASIC_MODEL_ID, V2_MODEL_ID]
        } else {
            &[]
        },
    )
    .unwrap()
    .receipt
    .unwrap();
    anki.notes.insert(note.id, note.clone());
    (s, anki, snapshot, note, receipt)
}

fn restore_replacement(
    s: &mut Setup,
    anki: &mut Anki,
    snapshot: Uuid,
    kind: Kind,
) -> linguist_application::restore::RestoreOutcome {
    let plan = plan_restore(&s.store, anki, snapshot, None).unwrap();
    assert!(
        plan.manual_next_steps
            .iter()
            .any(|line| line.contains("Upload"))
    );
    let mut decision = decision(snapshot, &plan.observed_state_digest);
    decision.accept_schema_change = kind == Kind::Migrate;
    let id = plan
        .note_id
        .or(plan.created_notes.first().map(|n| n.note_id))
        .unwrap();
    if kind == Kind::Create {
        decision.delete_created_notes = vec![id];
    }
    let note = anki.notes[&id].clone();
    let models: &[i64] = if kind == Kind::Migrate {
        &[BASIC_MODEL_ID, V2_MODEL_ID]
    } else {
        &[]
    };
    let checkpoint = checkpoint_for(s, &[&note], models, LATER + 2000);
    let mut request = request(snapshot, Some(decision), checkpoint);
    request.now_ms = LATER + 3000;
    restore(&mut s.store, &s.token, anki, &request).unwrap()
}

#[test]
fn an_update_undone_by_replacement_can_be_restored_again() {
    assert_replacement_restored(Kind::Update);
}

#[test]
fn a_migration_undone_by_replacement_can_be_restored_again() {
    assert_replacement_restored(Kind::Migrate);
}

#[test]
fn a_created_note_returned_by_replacement_can_be_deleted_again() {
    assert_replacement_restored(Kind::Create);
}

fn assert_replacement_restored(kind: Kind) {
    let (mut s, mut anki, snapshot, note, first) = replacement_case(kind);
    let outcome = restore_replacement(&mut s, &mut anki, snapshot, kind);
    assert_eq!(
        outcome.state,
        Some(OperationState::Committed),
        "{:?}",
        outcome.issues
    );
    assert_ne!(
        outcome.receipt.as_ref().unwrap().restore_operation,
        first.restore_operation
    );
    assert_eq!(
        s.store.restore_receipt(first.restore_operation).unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        s.store
            .restore_operations_for(first.target_operation)
            .unwrap()
            .len(),
        2
    );
    if kind == Kind::Create {
        assert!(!anki.notes.contains_key(&note.id));
    } else {
        let original = &s.store.snapshot(snapshot).unwrap().snapshot.originals[0];
        assert_eq!(anki.notes[&note.id].fields, original.fields);
        assert_eq!(anki.notes[&note.id].cards[0].id, note.cards[0].id);
        assert_eq!(
            anki.notes[&note.id].cards[0].history_digest,
            note.cards[0].history_digest
        );
    }
    assert!(
        plan_restore(&s.store, &mut anki, snapshot, None)
            .unwrap_err()
            .starts_with("RESTORE_ALREADY_RESTORED")
    );
}

#[test]
fn an_interrupted_second_restore_previews_and_resumes_the_same_journal() {
    let (mut s, mut anki, snapshot, _, _) = replacement_case(Kind::Update);
    anki.fault = Fault::LoseAfterEffect;
    let interrupted = restore_replacement(&mut s, &mut anki, snapshot, Kind::Update);
    let operation = interrupted.restore_operation.unwrap();
    let mutations = anki.mutations();
    let plan = plan_restore(&s.store, &mut anki, snapshot, None).unwrap();
    assert_eq!(plan.resume_operation, Some(operation));
    let outcome = resume(&mut s, &mut anki, snapshot);
    assert!(outcome.resumed);
    assert_eq!(outcome.restore_operation, Some(operation));
    assert_eq!(outcome.state, Some(OperationState::Committed));
    assert_eq!(anki.mutations(), mutations);
}

#[test]
fn a_later_apply_blocks_restoring_an_older_restored_snapshot() {
    let (mut s, mut anki, snapshot, _, _) = replacement_case(Kind::Update);
    // Restore the original values before applying the reviewed item again.
    let original = s.store.snapshot(snapshot).unwrap().snapshot.originals[0]
        .fields
        .clone();
    anki.notes.get_mut(&10).unwrap().fields = original;
    anki.notes.get_mut(&10).unwrap().tags = s.store.snapshot(snapshot).unwrap().snapshot.originals
        [0]
    .tags
    .clone();
    anki.notes.get_mut(&10).unwrap().cards[0].deck_id = HOME_DECK;
    let mut request = s.request();
    request.now_ms = LATER + 2000;
    let outcome = apply_item(&mut s.store, &s.token, &mut anki, &request).unwrap();
    assert_eq!(
        outcome.state,
        OperationState::Committed,
        "{:?}",
        outcome.issues
    );
    let mutations = anki.mutations();
    let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
    assert!(
        error.starts_with("RESTORE_SUPERSEDED_BY_LATER_APPLY"),
        "{error}"
    );
    assert!(error.contains(&outcome.snapshot_id.unwrap().to_string()));
    assert_eq!(anki.mutations(), mutations);
}

#[test]
fn a_restore_that_kept_every_applied_value_cannot_be_repeated() {
    for merged in [false, true] {
        let mut s = setup_with(Kind::Update, |doc| {
            // A current-format source whose tags already match the renderer:
            // keeping fields leaves only the deck for restore to change.
            let mut tags = render::tags(doc);
            tags.extend(["linguist".into(), "old".into()]);
            doc.sources[0].fields.remove("Language");
            doc.archives[0].original_fields.remove("Language");
            doc.sources[0].tags = tags;
        });
        let mut anki = Anki::new(&s, Kind::Update);
        let source = &s.plan.documents[0].sources[0];
        anki.notes.get_mut(&10).unwrap().fields = source.fields.clone();
        anki.notes.get_mut(&10).unwrap().tags = source.tags.clone();
        let (_, snapshot) = applied(&mut s, &mut anki, false);
        let fields = anki.notes[&10].fields.clone();
        let mut tags = anki.notes[&10].tags.clone();
        tags.sort();
        let outcome = restore_with(
            &mut s,
            &mut anki,
            snapshot,
            |d| {
                d.fields = fields
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.clone(),
                            if merged {
                                FieldChoice::Merged(value.clone())
                            } else {
                                FieldChoice::Current
                            },
                        )
                    })
                    .collect();
            },
            &[],
        )
        .unwrap();
        let receipt = outcome.receipt.unwrap();
        let projection: linguist_application::apply::NoteProjection = serde_json::from_slice(
            &s.store
                .asset(&receipt.observed_state_digest, 1024 * 1024)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(projection.fields, fields);
        assert_eq!(projection.tags, tags);
        let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
        assert!(error.starts_with("RESTORE_ALREADY_RESTORED"), "{error}");
    }
}

#[test]
fn a_partial_return_to_applied_fields_does_not_allow_a_second_restore() {
    let (s, mut anki, snapshot, _, _) = replacement_case(Kind::Update);
    anki.notes
        .get_mut(&10)
        .unwrap()
        .fields
        .insert("Meaning".into(), "a later edit".into());
    let mutations = anki.mutations();
    let error = plan_restore(&s.store, &mut anki, snapshot, None).unwrap_err();
    assert!(error.starts_with("RESTORE_ALREADY_RESTORED"), "{error}");
    assert_eq!(anki.mutations(), mutations);
}

// Model a process dying at a durable boundary, before later events existed.
fn rewind_restore_to(s: &Setup, operation: Uuid, keep: impl Fn(&OperationJournal) -> bool) {
    let db = rusqlite::Connection::open(s.root.join("state/state.sqlite3")).unwrap();
    let events: Vec<(u32, Vec<u8>)> = db
        .prepare(
            "SELECT sequence,body FROM journal_events WHERE operation=?1 ORDER BY sequence DESC",
        )
        .unwrap()
        .query_map([operation.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let sequence = events
        .into_iter()
        .find(|(_, body)| keep(&serde_json::from_slice::<OperationJournal>(body).unwrap()))
        .unwrap()
        .0;
    db.execute_batch("DROP TRIGGER journal_events_no_delete;")
        .unwrap();
    db.execute(
        "UPDATE journal_heads SET sequence=?1 WHERE operation=?2",
        rusqlite::params![sequence, operation.to_string()],
    )
    .unwrap();
    db.execute(
        "DELETE FROM journal_events WHERE operation=?1 AND sequence>?2",
        rusqlite::params![operation.to_string(), sequence],
    )
    .unwrap();
}

#[test]
fn a_new_session_closes_unsent_restore_work_and_allows_a_fresh_restore() {
    for with_media in [false, true] {
        let (mut s, mut anki, snapshot, operation) =
            crash_case(Fault::LoseBeforeEffect, !with_media);
        rewind_restore_to(&s, operation, |j| {
            if with_media {
                j.state == OperationState::Mutating
                    && j.steps[0].state == StepState::Verified
                    && j.steps[1].state == StepState::IntentRecorded
            } else {
                j.state == OperationState::Checkpointed
            }
        });
        anki.binding.session_epoch = Uuid::new_v4();
        let before = (anki.mutations(), anki.note_reads);
        let outcome = rebind(&mut s, &mut anki, snapshot);
        assert_eq!(
            outcome.state,
            Some(if with_media {
                OperationState::NeedsRecovery
            } else {
                OperationState::FailedBeforeWrite
            })
        );
        assert_eq!((anki.mutations(), anki.note_reads), before);
        assert_eq!(
            outcome.next_command,
            Some(format!("snapshots restore {snapshot}"))
        );
        assert!(
            outcome
                .issues
                .iter()
                .any(|i| i.code == "RESTORE_CLOSED_BEFORE_WRITE")
        );
        assert!(
            s.journal(operation)
                .steps
                .iter()
                .any(|s| s.state == StepState::IntentRecorded)
        );
        let fresh = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
        assert_ne!(fresh.restore_operation, Some(operation));
        assert_eq!(fresh.state, Some(OperationState::Committed));
        assert_eq!(s.journal(fresh.restore_operation.unwrap()).steps.len(), 1);
    }
}

#[test]
fn a_new_session_never_resends_a_restore_with_verified_media() {
    let (mut s, mut anki, snapshot, operation) = crash_case(Fault::LoseBeforeEffect, false);
    anki.binding.session_epoch = Uuid::new_v4();
    let before = anki.mutations();
    let outcome = rebind(&mut s, &mut anki, snapshot);
    assert_eq!(outcome.state, Some(OperationState::NeedsRecovery));
    assert_eq!(anki.mutations(), before);
    assert_eq!(
        s.journal(operation).steps[1].state,
        StepState::ObservedFailure
    );
    assert_eq!(
        outcome.next_command,
        Some(format!("snapshots restore {snapshot}"))
    );
    let fresh = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    assert_ne!(fresh.restore_operation, Some(operation));
    assert_eq!(fresh.state, Some(OperationState::Committed));
    assert_eq!(s.journal(fresh.restore_operation.unwrap()).steps.len(), 1);
}

#[test]
fn a_new_session_adopts_proven_restore_effects_without_mutating() {
    for fault in [Fault::LoseAfterEffect, Fault::UnknownAfterEffect] {
        let (mut s, mut anki, snapshot, operation) = crash_case(fault, true);
        let old_epoch = anki.binding.session_epoch;
        anki.binding.session_epoch = Uuid::new_v4();
        let before = anki.mutations();
        let outcome = rebind(&mut s, &mut anki, snapshot);
        assert_eq!(outcome.state, Some(OperationState::Committed));
        assert_eq!(outcome.target_state, OperationState::Restored);
        assert_eq!(anki.mutations(), before);
        let receipt = outcome.receipt.unwrap();
        assert_eq!(receipt.session_epoch, old_epoch);
        assert_eq!(s.journal(operation).binding.session_epoch, old_epoch);
        let evidence: serde_json::Value = serde_json::from_slice(
            &s.store
                .asset(&receipt.evidence_digest, 100 * 1024 * 1024)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            evidence["binding"]["session_epoch"],
            anki.binding.session_epoch.to_string()
        );
        let issue = outcome
            .issues
            .iter()
            .find(|i| i.code == "RESTORE_SESSION_REBOUND")
            .unwrap();
        assert!(issue.message.contains(&old_epoch.to_string()));
        assert!(
            issue
                .message
                .contains(&anki.binding.session_epoch.to_string())
        );
    }
}

#[test]
fn a_new_session_finalizes_a_committed_restore_using_only_its_receipt() {
    let mut s = setup(Kind::Update);
    let mut anki = Anki::new(&s, Kind::Update);
    let (target, snapshot) = applied(&mut s, &mut anki, false);
    let done = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
    rewind_restore_to(&s, target, |j| j.state == OperationState::Committed);
    anki.binding.session_epoch = Uuid::new_v4();
    let before = (anki.owners, anki.note_reads, anki.mutations());
    let restore_operation = done.restore_operation.unwrap();
    let sequence = s.store.journal(restore_operation).unwrap().sequence;
    let outcome = rebind(&mut s, &mut anki, snapshot);
    assert_eq!(outcome.target_state, OperationState::Restored);
    assert_eq!(outcome.receipt, done.receipt);
    assert_eq!(
        (anki.owners, anki.note_reads, anki.mutations()),
        (before.0 + 1, before.1, before.2)
    );
    assert_eq!(
        s.store.journal(restore_operation).unwrap().sequence,
        sequence
    );
}

#[test]
fn a_new_session_keeps_unproven_or_changed_restore_effects_stopped() {
    for fault in [Fault::UnknownNoEffect, Fault::LoseAfterEffect] {
        let (mut s, mut anki, snapshot, operation) = crash_case(fault, true);
        if fault == Fault::UnknownNoEffect {
            anki.notes
                .get_mut(&10)
                .unwrap()
                .fields
                .insert("Meaning".into(), "later edit".into());
        } else {
            anki.study();
        }
        anki.binding.session_epoch = Uuid::new_v4();
        let before = anki.mutations();
        let outcome = rebind(&mut s, &mut anki, snapshot);
        assert_eq!(outcome.state, Some(OperationState::NeedsRecovery));
        assert!(outcome.receipt.is_none());
        assert_eq!(anki.mutations(), before);
        assert_eq!(
            plan_restore(&s.store, &mut anki, snapshot, None)
                .unwrap()
                .resume_operation,
            Some(operation)
        );
    }
}

#[test]
fn a_changed_lineage_refuses_to_resume_a_restore() {
    let (mut s, mut anki, snapshot, _) = crash_case(Fault::LoseBeforeEffect, true);
    anki.binding.session_epoch = Uuid::new_v4();
    anki.binding.lineage_id = Uuid::new_v4();
    let before = (anki.owners, anki.mutations());
    let error = restore(
        &mut s.store,
        &s.token,
        &mut anki,
        &request(snapshot, None, Uuid::nil()),
    )
    .unwrap_err();
    assert!(error.starts_with("RESTORE_IDENTITY_MISMATCH"), "{error}");
    assert_eq!((anki.owners, anki.mutations()), before);
}

fn rebind(
    s: &mut Setup,
    anki: &mut Anki,
    snapshot: Uuid,
) -> linguist_application::restore::RestoreOutcome {
    linguist_application::restore::settle_rebound(&mut s.store, &s.token, anki, snapshot).unwrap()
}

#[test]
fn plain_resume_requires_explicit_rebind_after_a_session_change() {
    for fault in [Fault::LoseAfterEffect, Fault::UnknownAfterEffect] {
        let (mut s, mut anki, snapshot, _) = crash_case(fault, true);
        anki.binding.session_epoch = Uuid::new_v4();
        let before = (anki.owners, anki.mutations());
        let error = restore(
            &mut s.store,
            &s.token,
            &mut anki,
            &request(snapshot, None, Uuid::nil()),
        )
        .unwrap_err();
        assert!(error.starts_with("RESTORE_SESSION_CHANGED"), "{error}");
        assert!(error.contains(&format!("snapshots restore {snapshot} --rebind --apply")));
        assert_eq!((anki.owners, anki.mutations()), before);
        let result = rebind(&mut s, &mut anki, snapshot);
        assert_eq!(result.target_state, OperationState::Restored);
        assert_eq!(anki.mutations(), before.1);
    }
}

#[test]
fn rebind_closes_proven_absent_effects_and_allows_a_new_decision() {
    for fault in [Fault::LoseBeforeEffect, Fault::UnknownNoEffect] {
        let (mut s, mut anki, snapshot, operation) = crash_case(fault, true);
        anki.binding.session_epoch = Uuid::new_v4();
        let before = anki.mutations();
        let result = rebind(&mut s, &mut anki, snapshot);
        assert_eq!(result.state, Some(OperationState::FailedBeforeWrite));
        assert_eq!(anki.mutations(), before);
        assert!(
            result
                .issues
                .iter()
                .any(|i| i.code == "RESTORE_CLOSED_BEFORE_WRITE")
        );
        assert_eq!(
            result.next_command,
            Some(format!("snapshots restore {snapshot}"))
        );
        let fresh = restore_with(&mut s, &mut anki, snapshot, |_| {}, &[]).unwrap();
        assert_ne!(fresh.restore_operation, Some(operation));
        assert_eq!(fresh.target_state, OperationState::Restored);
    }
}

#[test]
fn rebind_keeps_pending_native_operations_open() {
    for status in [NativeStatus::Queued, NativeStatus::Running] {
        for fault in [Fault::LoseBeforeEffect, Fault::LoseAfterEffect] {
            let (mut s, mut anki, snapshot, operation) = crash_case(fault, true);
            let step = s.journal(operation).steps[0].id;
            anki.ledger.insert(step, status.clone());
            anki.binding.session_epoch = Uuid::new_v4();
            let before = anki.mutations();
            let outcome = rebind(&mut s, &mut anki, snapshot);
            assert_eq!(outcome.state, Some(OperationState::NeedsRecovery));
            assert!(
                !outcome
                    .issues
                    .iter()
                    .any(|i| i.code == "RESTORE_CLOSED_BEFORE_WRITE")
            );
            assert_eq!(anki.mutations(), before);
            assert_eq!(anki.ended, anki.owners);
        }
    }
}

#[test]
fn rebind_refuses_a_changed_profile_or_lineage() {
    for profile in [true, false] {
        let (mut s, mut anki, snapshot, _) = crash_case(Fault::LoseBeforeEffect, true);
        anki.binding.session_epoch = Uuid::new_v4();
        if profile {
            anki.binding.profile_fingerprint = "different".into();
        } else {
            anki.binding.lineage_id = Uuid::new_v4();
        }
        let before = (anki.owners, anki.mutations());
        let error = linguist_application::restore::settle_rebound(
            &mut s.store,
            &s.token,
            &mut anki,
            snapshot,
        )
        .unwrap_err();
        assert!(error.starts_with("RESTORE_IDENTITY_MISMATCH"), "{error}");
        assert_eq!((anki.owners, anki.mutations()), before);
    }
}

#[test]
fn rebind_requires_an_unresolved_restore_in_a_different_session() {
    let (mut s, mut anki, snapshot, _) = crash_case(Fault::LoseAfterEffect, true);
    let error =
        linguist_application::restore::settle_rebound(&mut s.store, &s.token, &mut anki, snapshot)
            .unwrap_err();
    assert_eq!(error, "RESTORE_REBIND_NOT_NEEDED");
    anki.binding.session_epoch = Uuid::new_v4();
    rebind(&mut s, &mut anki, snapshot);
    let error =
        linguist_application::restore::settle_rebound(&mut s.store, &s.token, &mut anki, snapshot)
            .unwrap_err();
    assert_eq!(error, "RESTORE_REBIND_NOTHING");
}

#[test]
fn rebind_releases_the_native_owner_when_journal_persistence_fails() {
    let (mut s, mut anki, snapshot, _) = crash_case(Fault::LoseAfterEffect, true);
    anki.binding.session_epoch = Uuid::new_v4();
    let db = rusqlite::Connection::open(s.root.join("state/state.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_rebind_journal BEFORE INSERT ON journal_events
         BEGIN SELECT RAISE(ABORT, 'injected persistence failure'); END;",
    )
    .unwrap();
    let before = (anki.owners, anki.ended, anki.mutations());
    let error =
        linguist_application::restore::settle_rebound(&mut s.store, &s.token, &mut anki, snapshot)
            .unwrap_err();
    assert!(
        error.starts_with("APPLY_LOCAL_DURABILITY_FAILED"),
        "{error}"
    );
    assert_eq!(
        (anki.owners, anki.ended, anki.mutations()),
        (before.0 + 1, before.1 + 1, before.2)
    );
}
