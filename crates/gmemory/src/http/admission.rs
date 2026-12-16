use axum::Extension;
use gobby_core::admission::{Admission, Caller};

/// The project a confined browser caller is held to, or `None` for every other caller,
/// whose project selector keeps its existing meaning.
pub(crate) fn confined(admission: Option<Extension<Admission>>) -> Option<String> {
    match admission {
        Some(Extension(Admission::Admitted(Caller::BrowserConfined(confinement)))) => {
            Some(confinement.project_id)
        }
        _ => None,
    }
}
