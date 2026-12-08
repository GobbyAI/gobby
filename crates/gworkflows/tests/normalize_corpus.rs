use gobby_workflows::normalize as normalize_api;

mod normalize_support;

use normalize_support::fixture::{self, Route};

#[test]
fn shell_lexing_vectors_replay_equal() {
    let corpus = fixture::load();
    fixture::verify_inventory(&corpus);
    fixture::verify_known_bad_ownership();
    normalize_support::entry::assert_rows(
        &corpus.vectors,
        Route::Public,
        normalize_support::entry::public,
    );
}
