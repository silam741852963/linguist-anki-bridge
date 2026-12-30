# SPDX-License-Identifier: GPL-3.0-or-later
"""Strict typed `labMutate` bodies for every lab-native-v1 variant.

Each envelope is exactly `{schema_version: 1, variant, body}`. Validation is
structural and bounded: it makes stored intent unambiguous and tamper-evident.
Collection preconditions (model, deck, source content, absence) are checked
again by the native preflight inside the serialized critical section.
"""

from .protocol import _digest

VOCAB_FIELDS = frozenset({
    "Expression", "Reading", "Pronunciation", "Meaning", "Usage", "Examples",
    "Picture", "Audio", "Kanji", "PersonalNotes", "Source", "Language",
    "SenseKey", "EnableProduction", "EnableSpelling", "ProductionPrompt",
    "SpellingPrompt", "ExplanationLanguage",
})
GRAMMAR_FIELDS = frozenset({
    "Pattern", "Meaning", "Formation", "Usage", "Examples", "ExercisePrompt",
    "ExerciseAnswer", "Audio", "PersonalNotes", "Source", "Language",
    "EnableApplication", "UseKey", "RecognitionPrompt", "ExplanationLanguage",
})
# WP-19 vocabulary model: fields only; languages and provenance travel as tags.
VOCAB_V3_FIELDS = frozenset({
    "Expression", "Pronunciation", "Meaning", "UsageExamples", "Picture",
    "Audio", "Kanji", "EnableProduction", "EnableSpelling",
})
ENGLISH_VOCAB_FIELDS = VOCAB_V3_FIELDS - {"Kanji"}
# WP-22 grammar model: by analogy with vocabulary v3.
GRAMMAR_V3_FIELDS = frozenset({
    "Pattern", "Meaning", "Formation", "Example", "UsageExamples",
    "ExercisePrompt", "ExerciseAnswer", "Audio", "EnableApplication",
})
# WP-23 grammar model: every example in Example, no exercise.
GRAMMAR_V4_FIELDS = frozenset({
    "Pattern", "Meaning", "Formation", "Example", "Usage", "Nuance",
})
# WP-28 drill model: a plain sentence rebuilt in its polite form by tapping.
DRILL_V1_FIELDS = frozenset({
    "Prompt", "Instruction", "Answer", "Changes", "Translation", "Data", "Kind",
    "Language", "Source",
})
FIELDS = {
    "Linguist Vocabulary v2": VOCAB_FIELDS,
    "Linguist Vocabulary v3": VOCAB_V3_FIELDS,
    "Linguist English Vocabulary v1": ENGLISH_VOCAB_FIELDS,
    "Linguist Grammar v2": GRAMMAR_FIELDS,
    "Linguist Grammar v3": GRAMMAR_V3_FIELDS,
    "Linguist Grammar v4": GRAMMAR_V4_FIELDS,
    "Linguist Drill v1": DRILL_V1_FIELDS,
}
VOCAB_MODELS = frozenset({"Linguist Vocabulary v2", "Linguist Vocabulary v3",
                          "Linguist English Vocabulary v1"})
BODY_KEYS = frozenset({
    "model_name", "model_manifest_digest", "deck_id", "fields", "tags",
    "marker_tag", "source_plan_digest", "checkpoint_digest", "binding",
    "expected_absent",
})
# WP-23: optional cards of a new split unit that copy a source card's schedule.
INHERIT_KEY = "inherit_schedule"
SCHEDULER_KEYS = frozenset({"queue", "type", "due", "ivl", "factor", "reps", "lapses",
                            "left", "odue", "flags", "memory_state"})
MAX_ID = 9_007_199_254_740_991
MAX_FIELD_BYTES = 262_144
MAX_MEDIA_BYTES = 256 * 1024 * 1024
PRECONDITION_PREFIX = "lab-jcs-v1:lab-apply-precondition-v1:"


class PayloadError(ValueError):
    pass


def _invalid():
    return PayloadError("BRIDGE_OPERATION_BODY_INVALID")


def _hash(value):
    try:
        return _digest(value)
    except ValueError:
        raise _invalid() from None


APPROVAL_KINDS = ("plan", "checkpoint", "model-install", "lab-restore-decision-v1",
                  "lab-merge-decision-v1")
RESTORE = "lab-restore-decision-v1"
# WP-24: a recorded duplicate-merge decision authorizes deleting the merged
# note after its survivor is applied, and recreating it on rollback.
MERGE = "lab-merge-decision-v1"
# A reviewed plan authorizes forward effects; an observed-state-bound restore
# decision authorizes reverse effects (and re-storing archived media).
VARIANT_APPROVAL = {
    "create_note": ("plan",),
    "update_note": ("plan",),
    "store_media": ("plan", RESTORE),
    "restore_note": (RESTORE,),
    "delete_unstudied_created_note": (RESTORE,),
    "delete_merged_note": (MERGE,),
    "recreate_deleted_note": (MERGE,),
    "export_checkpoint": ("checkpoint",),
    "install_model": ("model-install",),
    "update_model": ("model-install",),
}


def _plan_digest(value, kind="plan"):
    prefix = f"lab-jcs-v1:{kind}:"
    if type(value) is not str or not value.startswith(prefix):
        raise _invalid()
    _hash(value.removeprefix(prefix))
    return value


def approval_digest(value):
    """Any approval kind: a reviewed plan, a checkpoint export or a managed
    model install. Each variant accepts only its own kind."""
    for kind in APPROVAL_KINDS:
        if type(value) is str and value.startswith(f"lab-jcs-v1:{kind}:"):
            return _plan_digest(value, kind)
    raise _invalid()


def _precondition(value):
    if type(value) is not str or not value.startswith(PRECONDITION_PREFIX):
        raise _invalid()
    _hash(value.removeprefix(PRECONDITION_PREFIX))
    return value


def _note_id(value):
    if (type(value) is not str or not 1 <= len(value) <= 16 or value[0] == "0"
            or not value.isascii() or not value.isdecimal()
            or not 1 <= int(value) <= MAX_ID):
        raise _invalid()


def _int_id(value):
    if type(value) is not int or not 1 <= value <= MAX_ID:
        raise _invalid()
    return value


def _ordinal(value):
    if type(value) is not int or not 0 <= value < 1000:
        raise _invalid()
    return value


def _exact(body, keys):
    if type(body) is not dict or set(body) != set(keys):
        raise _invalid()


def _text(value, limit):
    if (type(value) is not str or len(value.encode("utf-8")) > limit or "\x00" in value):
        raise _invalid()
    return value


def _label(value, limit=255):
    if (type(value) is not str or not value.strip() or len(value.encode("utf-8")) > limit
            or any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in value)):
        raise _invalid()
    return value


def _tags(tags, *, minimum=0):
    if (type(tags) is not list or not minimum <= len(tags) <= 1000
            or any(type(tag) is not str or not 1 <= len(tag.encode("utf-8")) <= 100
                   or any(char.isspace() or ord(char) < 32 or 127 <= ord(char) <= 159
                          for char in tag)
                   for tag in tags)
            or len(set(tags)) != len(tags)):
        raise _invalid()
    return tags


def _field_map(fields):
    if type(fields) is not dict or not 1 <= len(fields) <= 128:
        raise _invalid()
    for name, value in fields.items():
        _label(name)
        _text(value, MAX_FIELD_BYTES)
    return fields


def media_name(name):
    """Collection media name: one path component, no hidden/reserved forms."""
    if (type(name) is not str or not name or len(name.encode("utf-8")) > 255
            or name in (".", "..") or name.startswith(".") or name != name.strip()
            or name.endswith(".") or any(char in name for char in '/\\:*|"<>?')
            or any(ord(char) < 32 or ord(char) == 127 for char in name)):
        raise _invalid()
    return name


def _migration(value):
    if value is None:
        return None
    _exact(value, {"source_model_id", "target_model_id", "target_model_name", "ordinal_map"})
    _int_id(value["source_model_id"])
    _int_id(value["target_model_id"])
    _label(value["target_model_name"])
    entries = value["ordinal_map"]
    if type(entries) is not list or not 1 <= len(entries) <= 64:
        raise _invalid()
    sources, targets = set(), set()
    for entry in entries:
        _exact(entry, {"source", "target"})
        sources.add(_ordinal(entry["source"]))
        targets.add(_ordinal(entry["target"]))
    if len(sources) != len(entries) or len(targets) != len(entries):
        raise _invalid()
    return value


def _inherit_schedule(entries):
    if type(entries) is not list or not 1 <= len(entries) <= 16:
        raise _invalid()
    ordinals = set()
    for entry in entries:
        _exact(entry, {"card_ordinal", "source_card_id", "scheduler"})
        ordinals.add(_ordinal(entry["card_ordinal"]))
        _int_id(entry["source_card_id"])
        scheduler = entry["scheduler"]
        _exact(scheduler, SCHEDULER_KEYS)
        for value in scheduler.values():
            if type(value) is not str or not value:
                raise _invalid()
            _text(value, 200)
    if len(ordinals) != len(entries):
        raise _invalid()


def _create_note(body, operation_id, approved_digest):
    if type(body) is dict and INHERIT_KEY in body:
        _inherit_schedule(body[INHERIT_KEY])
        _exact(body, BODY_KEYS | {INHERIT_KEY})
    else:
        _exact(body, BODY_KEYS)
    model = body["model_name"]
    if type(model) is not str or model not in FIELDS:
        raise _invalid()
    _hash(body["model_manifest_digest"])
    _hash(body["checkpoint_digest"])
    if _plan_digest(body["source_plan_digest"]) != approved_digest:
        raise _invalid()
    binding = body["binding"]
    _exact(binding, {"profile_fingerprint", "path_fingerprint"})
    _hash(binding["profile_fingerprint"])
    _hash(binding["path_fingerprint"])
    _note_id(body["deck_id"])
    marker = "lab_op_" + operation_id.replace("-", "")
    if body["marker_tag"] != marker or body["expected_absent"] is not True:
        raise _invalid()
    fields = body["fields"]
    if type(fields) is not dict or set(fields) != FIELDS[model]:
        raise _invalid()
    for value in fields.values():
        _text(value, MAX_FIELD_BYTES)
    if model == "Linguist Drill v1":
        if (any(not fields[key].strip() for key in ("Prompt", "Answer", "Data"))
                or fields["Language"] not in {"ja", "en"}):
            raise _invalid()
    elif (not fields["Expression" if model in VOCAB_MODELS else "Pattern"].strip()
            or not fields["Meaning"].strip()
            or fields.get("Language", "ja") not in {"ja", "en"}
            or (model == "Linguist Grammar v2" and
                (not fields["UseKey"].strip() or not fields["Formation"].strip()
                 or not fields["Examples"].strip()))
            or (model in ("Linguist Grammar v3", "Linguist Grammar v4") and
                (not fields["Formation"].strip() or not fields["Example"].strip()))):
        raise _invalid()
    switches = ("EnableProduction", "EnableSpelling", "EnableApplication")
    if any(fields.get(key, "") not in ("", "1") for key in switches):
        raise _invalid()
    tags = body["tags"]
    if type(tags) is not list or not 1 <= len(tags) <= 100:
        raise _invalid()
    _tags(tags)
    if marker not in tags:
        raise _invalid()


def _update_note(body, *_):
    keys = {"note_id", "expected_pre_digest", "migration", "fields", "add_tags", "deck_id"}
    # 0.7.1: `lab::` tags the CLI's render no longer derives; sent only when
    # there is one, never a user's own tag.
    _exact(body, keys | ({"remove_tags"} if "remove_tags" in body else set()))
    _int_id(body["note_id"])
    _precondition(body["expected_pre_digest"])
    _migration(body["migration"])
    _field_map(body["fields"])
    _tags(body["add_tags"])
    if "remove_tags" in body:
        removed = _tags(body["remove_tags"], minimum=1)
        if any(not tag.startswith("lab::") or tag in body["add_tags"] for tag in removed):
            raise _invalid()
    _int_id(body["deck_id"])


def _restore_note(body, *_):
    _exact(body, {"note_id", "expected_pre_digest", "migration", "fields", "tags",
                  "card_decks", "removed_card_ids"})
    _int_id(body["note_id"])
    _precondition(body["expected_pre_digest"])
    _migration(body["migration"])
    _field_map(body["fields"])
    _tags(body["tags"])
    decks = body["card_decks"]
    if type(decks) is not list or not 1 <= len(decks) <= 64:
        raise _invalid()
    kept = set()
    for entry in decks:
        _exact(entry, {"card_id", "deck_id"})
        kept.add(_int_id(entry["card_id"]))
        _int_id(entry["deck_id"])
    removed = body["removed_card_ids"]
    if type(removed) is not list or len(removed) > 64:
        raise _invalid()
    removed = {_int_id(card) for card in removed}
    if len(kept) != len(decks) or len(removed) != len(body["removed_card_ids"]) or kept & removed:
        raise _invalid()


def _delete_created(body, *_):
    _exact(body, {"note_id", "expected_pre_digest"})
    _int_id(body["note_id"])
    _precondition(body["expected_pre_digest"])


def _delete_merged(body, *_):
    _exact(body, {"note_id", "expected_pre_digest", "survivor_note_id", "survivor_model_name"})
    _int_id(body["note_id"])
    _int_id(body["survivor_note_id"])
    if body["note_id"] == body["survivor_note_id"]:
        raise _invalid()
    _precondition(body["expected_pre_digest"])
    _label(body["survivor_model_name"])


def _small_int(value, low=-(2 ** 53), high=2 ** 53):
    if type(value) is not int or not low <= value <= high:
        raise _invalid()


CARD_KEYS = {"id", "ordinal", "deck_id", "original_deck_id", "type", "queue", "due",
             "interval", "ease_factor", "repetitions", "lapses", "remaining_steps",
             "original_due", "flags", "custom_data"}
REVIEW_KEYS = {"id", "card_id", "usn", "ease", "interval", "previous_interval", "factor",
               "time", "type"}


def _recreate(body, *_):
    _exact(body, {"note", "cards", "reviews", "expected_absent"})
    if body["expected_absent"] is not True:
        raise _invalid()
    note = body["note"]
    _exact(note, {"id", "guid", "model_id", "fields", "tags"})
    _int_id(note["id"])
    _int_id(note["model_id"])
    _text(note["guid"], 64)
    if type(note["fields"]) is not list or not 1 <= len(note["fields"]) <= 128:
        raise _invalid()
    for value in note["fields"]:
        _text(value, MAX_FIELD_BYTES)
    if type(note["tags"]) is not list or len(note["tags"]) > 256:
        raise _invalid()
    for tag in note["tags"]:
        _text(tag, 512)
    cards = body["cards"]
    if type(cards) is not list or not 1 <= len(cards) <= 64:
        raise _invalid()
    ids = set()
    for card in cards:
        _exact(card, CARD_KEYS)
        _int_id(card["id"])
        _int_id(card["deck_id"])
        _ordinal(card["ordinal"])
        ids.add(card["id"])
        for key in CARD_KEYS - {"id", "deck_id", "ordinal", "custom_data"}:
            _small_int(card[key])
        _text(card["custom_data"], 4096)
    if len(ids) != len(cards):
        raise _invalid()
    reviews = body["reviews"]
    if type(reviews) is not list or len(reviews) > 20000:
        raise _invalid()
    for review in reviews:
        _exact(review, REVIEW_KEYS)
        _int_id(review["id"])
        if review["card_id"] not in ids:
            raise _invalid()
        for key in REVIEW_KEYS - {"id", "card_id"}:
            _small_int(review[key])


def _store_media(body, *_):
    _exact(body, {"filename", "sha256", "size_bytes", "staged_asset"})
    media_name(body["filename"])
    _hash(body["sha256"])
    if body["staged_asset"] != body["sha256"]:
        raise _invalid()
    if type(body["size_bytes"]) is not int or not 0 <= body["size_bytes"] <= MAX_MEDIA_BYTES:
        raise _invalid()


def _manifest(manifest):
    """A managed manifest: a known name, its exact field set and 1-16 templates."""
    _exact(manifest, {"name", "version", "fields", "templates", "css"})
    if manifest["name"] not in FIELDS:
        raise _invalid()
    if type(manifest["version"]) is not int or not 1 <= manifest["version"] <= 1000:
        raise _invalid()
    fields = manifest["fields"]
    if type(fields) is not list or set(fields) != FIELDS[manifest["name"]] \
            or len(fields) != len(FIELDS[manifest["name"]]):
        raise _invalid()
    templates = manifest["templates"]
    if type(templates) is not list or not 1 <= len(templates) <= 16:
        raise _invalid()
    ordinals, names = set(), set()
    for template in templates:
        _exact(template, {"name", "ordinal", "front", "back"})
        names.add(_label(template["name"]))
        ordinals.add(_ordinal(template["ordinal"]))
        _text(template["front"], MAX_FIELD_BYTES)
        _text(template["back"], MAX_FIELD_BYTES)
    if ordinals != set(range(len(templates))) or len(names) != len(templates):
        raise _invalid()
    _text(manifest["css"], MAX_FIELD_BYTES)


def _install_model(body, *_):
    _exact(body, {"manifest", "manifest_digest", "expected_absent"})
    _manifest(body["manifest"])
    _hash(body["manifest_digest"])
    if body["expected_absent"] is not True:
        raise _invalid()


def _update_model(body, *_):
    """WP-27: templates and CSS of an existing managed note type, in place."""
    _exact(body, {"manifest", "manifest_digest", "model_id", "expected_prior_digest"})
    _manifest(body["manifest"])
    _hash(body["manifest_digest"])
    _hash(body["expected_prior_digest"])
    if type(body["model_id"]) is not int or body["model_id"] <= 0 \
            or body["expected_prior_digest"] == body["manifest_digest"]:
        raise _invalid()


def _export_checkpoint(body, *_):
    _exact(body, {"include_media", "include_scheduling"})
    if type(body["include_media"]) is not bool or body["include_scheduling"] is not True:
        raise _invalid()


VALIDATORS = {
    "create_note": _create_note,
    "update_note": _update_note,
    "restore_note": _restore_note,
    "delete_unstudied_created_note": _delete_created,
    "delete_merged_note": _delete_merged,
    "recreate_deleted_note": _recreate,
    "store_media": _store_media,
    "install_model": _install_model,
    "update_model": _update_model,
    "export_checkpoint": _export_checkpoint,
}


def validate_body(variant, body, *, operation_id, approved_digest):
    """Exact bounded body for one variant; grants no dispatch by itself."""
    validator = VALIDATORS.get(variant)
    if validator is None:
        raise PayloadError("BRIDGE_OPERATION_VARIANT_UNAVAILABLE")
    if not any(type(approved_digest) is str
               and approved_digest.startswith(f"lab-jcs-v1:{kind}:")
               for kind in VARIANT_APPROVAL[variant]):
        raise _invalid()
    approval_digest(approved_digest)
    validator(body, operation_id, approved_digest)
    return None
