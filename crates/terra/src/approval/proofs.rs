use super::{
    ApplyEffect, ApprovalMode, FileHashes, ReviewAction, TrustArgs, decide_review_action,
    needs_review,
};

/// Only `reconfigure` of a box that already has this recipe and these host paths asks nothing.
#[kani::proof]
#[kani::unwind(1)]
fn only_an_unchanged_reconfigure_skips_the_review() {
    let effect = match kani::any::<u8>() % 3 {
        0 => ApplyEffect::Setup,
        1 => ApplyEffect::Update,
        _ => ApplyEffect::Import,
    };
    let is_recipe_changed: bool = kani::any();
    let are_paths_changed: bool = kani::any();
    let is_reviewed = needs_review(effect, is_recipe_changed, are_paths_changed);
    let is_unchanged = !is_recipe_changed && !are_paths_changed;
    assert!(is_reviewed != (effect == ApplyEffect::Update && is_unchanged));
    kani::cover!(is_reviewed && effect == ApplyEffect::Update);
    kani::cover!(is_reviewed && is_unchanged);
    kani::cover!(!is_reviewed);
}

fn flag(value: u8) -> Option<Option<String>> {
    match value {
        0 => None,
        1 => Some(None),
        2 => Some(Some(String::from("aa"))),
        3 => Some(Some(String::from("bb"))),
        4 => Some(Some(String::from("ab"))),
        5 => Some(Some(String::from("aa0"))),
        _ => Some(Some(String::from("b"))),
    }
}

/// A recipe applies unasked only when every file that shaped it is trusted: the recipe, and
/// `terra.yaml` when an entry chose it. A wrong hash or a stray flag refuses even a preview.
#[kani::proof]
#[kani::unwind(5)]
fn a_review_applies_only_when_approved() {
    let recipe = kani::any::<u8>() % 7;
    let manifest = kani::any::<u8>() % 7;
    let has_entry: bool = kani::any();
    let is_apply: bool = kani::any();
    let is_at_a_terminal: bool = kani::any();
    let trust = TrustArgs {
        trust_recipe: flag(recipe),
        trust_manifest: flag(manifest),
    };
    let hashes = FileHashes {
        recipe_hash: String::from("aa"),
        manifest_hash: has_entry.then(|| String::from("bb")),
    };
    let mode = if is_apply {
        ApprovalMode::Apply
    } else {
        ApprovalMode::DryRun
    };
    let action = decide_review_action(mode, &trust, &hashes, is_at_a_terminal);
    let valid_recipe = matches!(recipe, 0..=2);
    let valid_manifest = manifest == 0 || (has_entry && recipe != 0 && matches!(manifest, 1 | 3));
    assert!(action.is_ok() == (valid_recipe && valid_manifest));
    kani::cover!(action.is_err() && !valid_recipe && valid_manifest);
    kani::cover!(action.is_err() && recipe == 1 && has_entry && manifest == 2);
    kani::cover!(action.is_err() && recipe == 0 && has_entry && manifest == 1);
    kani::cover!(action.is_err() && recipe == 2 && !has_entry && manifest == 1);
    let Ok(action) = action else { return };
    let is_trusted = recipe != 0 && (!has_entry || manifest != 0);
    assert!((action == ReviewAction::Preview) == !is_apply);
    assert!((action == ReviewAction::Apply) == (is_apply && is_trusted));
    assert!((action == ReviewAction::Ask) == (is_apply && !is_trusted && is_at_a_terminal));
    assert!((action == ReviewAction::Refuse) == (is_apply && !is_trusted && !is_at_a_terminal));
    kani::cover!(action == ReviewAction::Preview && is_trusted);
    kani::cover!(action == ReviewAction::Apply && recipe == 1 && !has_entry);
    kani::cover!(action == ReviewAction::Apply && recipe == 1 && manifest == 1);
    kani::cover!(action == ReviewAction::Apply && recipe == 2 && manifest == 3);
    kani::cover!(action == ReviewAction::Ask && recipe != 0);
    kani::cover!(action == ReviewAction::Refuse && recipe != 0);
    kani::cover!(action == ReviewAction::Refuse && recipe == 0);
}
