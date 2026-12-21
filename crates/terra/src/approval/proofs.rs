use super::{
    ApplyAction, Approval, RecipeCarrier, RecipeTrust, decide_review_action, is_recipe_changed,
};

/// An import, or a recipe the box has not applied, is always a changed recipe, even an import of
/// the applied text. Only an applied recipe from a file or terra.yaml is unchanged.
#[kani::proof]
#[kani::unwind(2)]
fn an_import_or_an_unapplied_recipe_is_always_changed() {
    let carrier = match kani::any::<u8>() % 3 {
        0 => RecipeCarrier::File,
        1 => RecipeCarrier::Manifest,
        _ => RecipeCarrier::StorageArtifact,
    };
    let is_import = matches!(carrier, RecipeCarrier::StorageArtifact);
    let is_text_applied: bool = kani::any();
    let is_changed = is_recipe_changed(carrier, is_text_applied);
    assert!(is_changed == (is_import || !is_text_applied));
    kani::cover!(!is_text_applied && !is_import && is_changed);
    kani::cover!(is_text_applied && is_import && is_changed);
    kani::cover!(is_text_applied && !is_import && !is_changed);
}

/// A review applies without asking only under `--trust-recipe` with no hash or with this very
/// review's hash, and asks only on an apply at a terminal with no trust given. A dry run never
/// applies or asks, a hash of another review always refuses, and with no trust and no terminal
/// the review refuses.
#[kani::proof]
#[kani::unwind(5)]
fn a_review_applies_only_when_approved() {
    let review_hash = "h1";
    let reviewed = match kani::any::<u8>() % 7 {
        0 => "h1",
        1 => "h2",
        2 => "x1",
        3 => "h1x",
        4 => "H1",
        5 => "h",
        _ => "",
    };
    let trust = match kani::any::<u8>() % 3 {
        0 => RecipeTrust::Absent,
        1 => RecipeTrust::AnyRecipe,
        _ => RecipeTrust::Reviewed(String::from(reviewed)),
    };
    let is_apply: bool = kani::any();
    let is_at_a_terminal: bool = kani::any();
    let approval = if is_apply {
        Approval::Apply {
            trust: trust.clone(),
        }
    } else {
        Approval::DryRun {
            trust: trust.clone(),
        }
    };
    let action = decide_review_action(&approval, review_hash, is_at_a_terminal);

    let is_untrusted = matches!(trust, RecipeTrust::Absent);
    let is_other_review = matches!(&trust, RecipeTrust::Reviewed(hash) if hash != review_hash);
    let is_trusted = !is_untrusted && !is_other_review;
    assert!((action == ApplyAction::WarnAndApply) == (is_apply && is_trusted));
    assert!((action == ApplyAction::ReportOnly) == (!is_apply && is_trusted));
    assert!((action == ApplyAction::Ask) == (is_apply && is_untrusted && is_at_a_terminal));
    assert!(
        (action == ApplyAction::ReportQuestion) == (!is_apply && is_untrusted && is_at_a_terminal)
    );
    assert!((action == ApplyAction::RefuseUnasked) == (is_untrusted && !is_at_a_terminal));
    assert!((action == ApplyAction::RefuseAnotherReview) == is_other_review);
    kani::cover!(action == ApplyAction::WarnAndApply && matches!(trust, RecipeTrust::AnyRecipe));
    kani::cover!(action == ApplyAction::WarnAndApply && matches!(trust, RecipeTrust::Reviewed(_)));
    kani::cover!(action == ApplyAction::Ask);
    kani::cover!(action == ApplyAction::ReportOnly);
    kani::cover!(action == ApplyAction::ReportQuestion);
    kani::cover!(action == ApplyAction::RefuseUnasked);
    kani::cover!(action == ApplyAction::RefuseAnotherReview && is_at_a_terminal);
    kani::cover!(action == ApplyAction::RefuseAnotherReview && !is_at_a_terminal);
}
