//! Attachment content paths for history projection at the namespace cut.

use uuid::Uuid;

/// The attachment route namespace selected by the coordinated activation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AttachmentNamespace {
    /// History retains its stored attachment URLs.
    #[default]
    Legacy,
    /// Eligible stored attachment URLs can be projected into the hub namespace.
    Canonical,
}

impl AttachmentNamespace {
    pub(crate) fn storage_path(self, mut legacy_path: String) -> String {
        if self == Self::Canonical && legacy_path.starts_with("_personal/") {
            return legacy_path.split_off("_personal/".len());
        }
        legacy_path
    }

    /// Returns the canonical content path once the hub attachment namespace is active.
    pub fn canonical_content_path(self, id: Uuid) -> Option<String> {
        match self {
            Self::Legacy => None,
            Self::Canonical => Some(format!("/api/hub/chat/attachments/{id}/content")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATTACHMENT_ID: Uuid = Uuid::from_u128(0x02e3d1b8_c862_49ba_a32e_8d437e77c1c5);

    #[test]
    fn legacy_leaves_attachment_urls_unprojected() {
        assert_eq!(
            AttachmentNamespace::default().canonical_content_path(ATTACHMENT_ID),
            None
        );
    }

    #[test]
    fn canonical_projects_the_attachment_content_path() {
        let path = AttachmentNamespace::Canonical.canonical_content_path(ATTACHMENT_ID);

        assert_eq!(
            path.as_deref(),
            Some("/api/hub/chat/attachments/02e3d1b8-c862-49ba-a32e-8d437e77c1c5/content")
        );
    }
}
