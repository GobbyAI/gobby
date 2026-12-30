//! Promotion of a node bundle whose manifest was authenticated by the caller.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use super::super::SET_MEMBERS;
use super::preflight_candidates;
use super::stage::stage_bundle_member;
use super::stamps::{write_schema_stamp, write_stamp};
use super::swap::{PreparedSwap, ReleaseCheck, SwapMember, SwapReport, SwapRequest, swap_prepared};
use super::trust::trusted_bin_dir;

/// Member names in bundle promotion order.
pub const NODE_BUNDLE_MEMBERS: [&str; 6] = ["gdaemon", "gcode", "ghook", "gmcp", "gterm", "gobby"];

/// The caller supplies the authenticated manifest and its entries for this platform.
pub struct BundlePromotion<'a> {
    pub source_dir: &'a Path,
    pub bin_dir: &'a Path,
    pub versions: &'a BTreeMap<String, String>,
    pub digests: &'a BTreeMap<String, String>,
    pub manifest_bytes: &'a [u8],
}

/// Stage and sign all members, verify schema agreement, then promote and write the
/// schema and node release stamps. The staged bytes must match the signed digests
/// before the core signs or executes any member.
pub fn promote_verified_node_bundle(request: BundlePromotion<'_>) -> SwapReport {
    prepare_bundle(request).unwrap_or_else(SwapReport::preparation_failed)
}

fn prepare_bundle(request: BundlePromotion<'_>) -> io::Result<SwapReport> {
    let bin_dir = trusted_bin_dir(request.bin_dir)?;
    let mut staged = Vec::with_capacity(NODE_BUNDLE_MEMBERS.len());
    let mut signed_digests = BTreeMap::new();
    for name in NODE_BUNDLE_MEMBERS {
        let version = member_value(request.versions, name, "version")?;
        let digest = member_value(request.digests, name, "SHA-256 digest")?;
        let (candidate, signed_digest) = stage_bundle_member(
            name,
            &request.source_dir.join(name),
            &bin_dir,
            version,
            digest,
        )
        .map_err(io::Error::other)?;
        signed_digests.insert(name, signed_digest);
        staged.push((name, candidate));
    }

    let coherent = staged
        .iter()
        .filter(|(name, _)| SET_MEMBERS.contains(name))
        .map(|(name, candidate)| ((*name).to_owned(), candidate.path().to_owned()))
        .collect();
    let agreement = preflight_candidates(&coherent, &bin_dir, true).map_err(io::Error::other)?;
    let (_, identity) = agreement
        .members
        .first()
        .ok_or_else(|| io::Error::other("missing node schema identity"))?;
    let members: Vec<_> = staged
        .iter()
        .map(|(_, staged)| SwapMember {
            staged,
            receipt: None,
            source_commit: None,
        })
        .collect();
    let swap = PreparedSwap::for_bundle(
        SwapRequest {
            bin_dir: &bin_dir,
            members: &members,
            hold_token: None,
        },
        &signed_digests,
    )?;
    Ok(swap_prepared(
        swap,
        ReleaseCheck::Skip,
        |_, _, _| Ok(()),
        |directory, settled| {
            if settled {
                write_schema_stamp(directory, identity)?;
                write_stamp(directory, ".node-release.json", request.manifest_bytes)?;
            }
            Ok(())
        },
    ))
}

fn member_value<'a>(
    members: &'a BTreeMap<String, String>,
    name: &str,
    field: &str,
) -> io::Result<&'a str> {
    members.get(name).map(String::as_str).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("missing {field} for {name}"),
        )
    })
}
