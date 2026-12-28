use super::{HubConfigCapture, ServiceConfigSelection};

#[test]
fn service_selection_sets_capture_strictness() {
    assert_eq!(
        ServiceConfigSelection::database_only().hub_capture(),
        HubConfigCapture::DeferredBestEffort
    );
    assert_eq!(
        ServiceConfigSelection::hybrid_search().hub_capture(),
        HubConfigCapture::ImmediateBestEffort
    );
    assert_eq!(
        ServiceConfigSelection::all().hub_capture(),
        HubConfigCapture::Required
    );
    assert_eq!(
        ServiceConfigSelection::vectors().hub_capture(),
        HubConfigCapture::Required
    );
}
