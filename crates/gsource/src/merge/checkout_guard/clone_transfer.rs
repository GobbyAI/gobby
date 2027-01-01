//! Local object transfer between distinct held repositories, without a transport helper.

use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::GitExit;

use super::{
    ChangeError, CheckoutAuthority, GitVerificationError as Error, GuardedCheckout, checked_oid,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporaryRef {
    Absent,
    Owned,
    Foreign,
}

impl GuardedCheckout {
    pub async fn open_clone(path: &Path, timeout: Duration) -> Result<Self, Error> {
        if !std::fs::symlink_metadata(path.join(".git")).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(Error::RefusedCheckout);
        }
        let checkout = Self::open_landing(path, timeout).await?;
        if checkout.0.git_dir != path.join(".git") {
            return Err(Error::RefusedCheckout);
        }
        Ok(checkout)
    }

    pub fn identity(&self) -> serde_json::Value {
        self.0.identity()
    }

    pub async fn tracked_diff(&self, path: &str) -> Result<String, Error> {
        self.0
            .text(&[
                "diff",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--",
                path,
            ])
            .await
    }

    pub async fn validate_ref(&self, reference: &str) -> Result<(), Error> {
        if !reference.starts_with("refs/heads/") {
            return Err(Error::RefusedCommand);
        }
        self.0.text(&["check-ref-format", reference]).await?;
        Ok(())
    }

    /// A temporary bundle binds the exported ref and OID, and avoids running the
    /// other repository's upload-pack as part of an import.
    pub async fn import_objects<A: CheckoutAuthority>(
        &self,
        source: &Self,
        reference: &str,
        oid: &str,
        authority: &A,
    ) -> Result<(), ChangeError<A::Error>> {
        source
            .validate_ref(reference)
            .await
            .map_err(ChangeError::Refused)?;
        checked_oid(oid).map_err(ChangeError::Refused)?;
        source.0.verify().await.map_err(ChangeError::Refused)?;
        self.0.verify().await.map_err(ChangeError::Refused)?;
        let scratch =
            tempfile::tempdir().map_err(|_| ChangeError::Refused(Error::ExecutionUnavailable))?;
        let bundle = scratch.path().join("objects.bundle");
        let path = bundle
            .to_str()
            .ok_or(ChangeError::Refused(Error::RefusedCheckout))?;
        let created = source
            .0
            .run(&["bundle", "create", path, reference])
            .await
            .map_err(ChangeError::Refused)?;
        if created.status != GitExit::Code(0) {
            return Err(ChangeError::Refused(Error::RefusedCheckout));
        }
        let bound = source
            .0
            .text(&["bundle", "list-heads", path, reference])
            .await
            .map_err(ChangeError::Refused)?;
        if bound.trim() != format!("{oid} {reference}") {
            return Err(ChangeError::Refused(Error::RefusedCheckout));
        }
        source.current().map_err(ChangeError::Refused)?;
        self.checked_command(authority, &["bundle", "unbundle", path])
            .await
    }

    pub async fn temporary_ref(
        &self,
        reference: &str,
        oid: &str,
        marker: &str,
    ) -> Result<TemporaryRef, Error> {
        self.validate_ref(reference).await?;
        let entries = self
            .0
            .text(&[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                reference,
            ])
            .await?;
        let Some(entry) = entries
            .lines()
            .find(|line| line.split('\0').next() == Some(reference))
        else {
            return Ok(TemporaryRef::Absent);
        };
        let mut parts = entry.split('\0').skip(1);
        if parts.next() != Some(oid) || parts.next() != Some("") {
            return Ok(TemporaryRef::Foreign);
        }
        let expected = format!("{oid}\0{marker}");
        let latest = self
            .0
            .text(&["reflog", "show", "-1", "--format=%H%x00%gs", reference])
            .await?;
        Ok(if latest.trim_end() == expected {
            TemporaryRef::Owned
        } else {
            TemporaryRef::Foreign
        })
    }

    pub async fn create_temporary_ref<A: CheckoutAuthority>(
        &self,
        authority: &A,
        reference: &str,
        oid: &str,
        marker: &str,
    ) -> Result<(), ChangeError<A::Error>> {
        self.validate_ref(reference)
            .await
            .map_err(ChangeError::Refused)?;
        checked_oid(oid).map_err(ChangeError::Refused)?;
        let absent = "0".repeat(oid.len());
        self.checked_command(
            authority,
            &[
                "update-ref",
                "--no-deref",
                "--create-reflog",
                "-m",
                marker,
                reference,
                oid,
                &absent,
            ],
        )
        .await
    }

    pub async fn remove_temporary_ref<A: CheckoutAuthority>(
        &self,
        authority: &A,
        reference: &str,
        oid: &str,
        marker: &str,
    ) -> Result<(), ChangeError<A::Error>> {
        if self
            .temporary_ref(reference, oid, marker)
            .await
            .map_err(ChangeError::Refused)?
            != TemporaryRef::Owned
        {
            return Err(ChangeError::Refused(Error::RefusedCheckout));
        }
        self.checked_command(
            authority,
            &["update-ref", "--no-deref", "-d", reference, oid],
        )
        .await
    }

    pub async fn recorded_landing(
        &self,
        reference: &str,
        marker: &str,
    ) -> Result<Option<String>, Error> {
        self.validate_ref(reference).await?;
        let text = self
            .0
            .text(&["reflog", "show", "--format=%H%x00%gs", reference])
            .await?;
        let mut entries = text.lines().filter_map(|line| {
            let (oid, message) = line.split_once('\0')?;
            message
                .strip_prefix(marker)?
                .starts_with(':')
                .then_some(oid)
        });
        let Some(oid) = entries.next() else {
            return Ok(None);
        };
        checked_oid(oid)?;
        if entries.next().is_some() {
            return Err(Error::RefusedCheckout);
        }
        Ok(Some(oid.to_owned()))
    }

    pub async fn parents(&self, oid: &str) -> Result<Vec<String>, Error> {
        checked_oid(oid)?;
        Ok(self
            .0
            .text(&["show", "-s", "--format=%P", oid])
            .await?
            .split_whitespace()
            .map(str::to_owned)
            .collect())
    }

    async fn checked_command<A: CheckoutAuthority>(
        &self,
        authority: &A,
        args: &[&str],
    ) -> Result<(), ChangeError<A::Error>> {
        self.0.verify().await.map_err(ChangeError::Refused)?;
        authority.check().await.map_err(ChangeError::Denied)?;
        let result = self.0.run(args).await;
        authority
            .check()
            .await
            .map_err(|_| ChangeError::Unsettled)?;
        let result = result.map_err(|_| ChangeError::Unsettled)?;
        if result.status != GitExit::Code(0) {
            return Err(ChangeError::Unsettled);
        }
        Ok(())
    }
}
