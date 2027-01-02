#!/usr/bin/env bash
# Build signed node bundles from the pinned releases and local gdaemon archives.
set +x
set -euo pipefail

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

verify_signature() {
    local file=$1
    openssl pkeyutl -verify -pubin -inkey "$public_key" -rawin \
        -in "$file" -sigfile "$file.sig" > /dev/null
}

# Check one exact filename. The signed list may also describe Windows archives
# and checksum sidecars that are outside the Unix bundle.
verify_archive() {
    local archive=$1
    local sums=$2
    local name=${archive##*/}
    local expected actual
    expected=$(awk -v name="$name" '
        substr($0, 67) == name && substr($0, 65, 2) ~ /^ [ *]$/ {
            count++
            digest = substr($0, 1, 64)
        }
        END {
            if (count != 1 || length(digest) != 64 || digest ~ /[^0-9a-f]/) exit 1
            print digest
        }
    ' "$sums") || fail "Missing or invalid checksum for $name"
    actual=$(sha256sum < "$archive")
    [[ ${actual%% *} == "$expected" ]] || fail "SHA-256 mismatch for $name"
}

schema_identity() {
    local program=$1
    shift
    run_probe "$program" "$@" | jq -cesS '
        def integer: type == "number" and floor == .;
        select(length == 1) | .[0]
        | select(keys == ["assets_root_hash", "baseline_checksum", "baseline_version",
                          "latest_checksum", "latest_version", "runner_protocol"])
        | select(all(.runner_protocol, .baseline_version, .latest_version; integer))
        | select(all(.assets_root_hash, .baseline_checksum, .latest_checksum; type == "string"))
    '
}

run_probe() (
    cd -- "$stage/probe-home"
    # The signed binaries only need to report their build identity. Keep the
    # release job environment and credentials out of those processes.
    env -i PATH=/usr/bin:/bin HOME="$PWD" "$@"
)

prepare() {
    local -a triples=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
    local -a tags=(gclient gdaemon gcode ghook gmcp gterm)
    local -a packages=(gobby-client gobby-daemon gobby-code gobby-hooks gobby-mcp gobby-terminal)
    local metadata
    metadata=$(cd -- "$repo_root" && cargo metadata --no-deps --format-version 1)
    local i j binary version member_tag source archive label digest payload triple
    local versions='{}' members='{}' daemon_version=''
    local -a patterns outputs

    for i in "${!binaries[@]}"; do
        binary=${binaries[i]}
        version=$(jq -er --arg package "${packages[i]}" '
            [.packages[] | select(.name == $package) | .version]
            | select(length == 1) | .[0] | select(test("^[0-9][0-9A-Za-z.+-]*$"))
        ' <<< "$metadata") || fail "Missing workspace version for ${packages[i]}"
        versions=$(jq -c --arg binary "$binary" --arg version "$version" \
            '.[$binary] = $version' <<< "$versions")
        member_tag=${tags[i]}-v$version
        if [[ $binary == gdaemon ]]; then
            [[ $tag == "$member_tag" ]] || fail "Release tag $tag does not match $member_tag"
            daemon_version=$version
        fi
    done

    for i in "${!binaries[@]}"; do
        binary=${binaries[i]}
        version=$(jq -r --arg binary "$binary" '.[$binary]' <<< "$versions")
        member_tag=${tags[i]}-v$version
        if [[ $binary == gdaemon ]]; then
            source=$workspace
        else
            source=$stage/$binary
            mkdir -- "$source"
            patterns=(--pattern SHA256SUMS --pattern SHA256SUMS.sig --pattern release-tag)
            for triple in "${triples[@]}"; do
                patterns+=(--pattern "$binary-$triple.tar.gz")
            done
            gh release download "$member_tag" --dir "$source" \
                --repo "${GITHUB_REPOSITORY:-GobbyAI/gobby}" "${patterns[@]}" \
                || fail "Cannot download member release $member_tag"
            verify_signature "$source/SHA256SUMS" || fail "Invalid signature for $member_tag"
            verify_archive "$source/release-tag" "$source/SHA256SUMS"
            cmp -s "$source/release-tag" <(printf '%s\n' "$member_tag") \
                || fail "Signed release identity does not match $member_tag"
        fi
        for j in "${!labels[@]}"; do
            label=${labels[j]}
            archive=$source/$binary-${triples[j]}.tar.gz
            [[ -f $archive ]] || fail "Missing archive ${archive##*/} in $member_tag"
            if [[ $binary != gdaemon ]]; then
                verify_archive "$archive" "$source/SHA256SUMS"
            fi
            payload=$stage/node-inputs/$label/gobby-node
            mkdir -p -- "$payload"
            tar -xOzf "$archive" -- "$binary" > "$payload/$binary" \
                || fail "Cannot read $binary from ${archive##*/}"
            [[ -s $payload/$binary ]] || fail "Empty $binary in ${archive##*/}"
            chmod 0755 "$payload/$binary"
            digest=$(sha256sum < "$payload/$binary")
            members=$(jq -c --arg target "$label" --arg binary "$binary" --arg sha "${digest%% *}" \
                '.[$target][$binary] = $sha' <<< "$members")
        done
    done

    jq -n --arg release "$daemon_version" --argjson versions "$versions" \
        --argjson members "$members" '{release: $release, versions: $versions, members: $members}' \
        > "$stage/node-inputs/node-release.json"
    # The release workflow's prepare-bundles job owns this workspace exclusively.
    # Other callers must also provide a workspace with a single writer.
    local destination=$workspace/node-inputs
    if [[ -e $destination || -L $destination ]]; then
        fail "Bundle input destination already exists: $destination"
    fi
    # Address the parent so mv always uses the source basename, even if the destination appears.
    mv -n -- "$stage/node-inputs" "$workspace/"
    # Some implementations return success when -n skips the move.
    [[ ! -e $stage/node-inputs ]] || fail "Bundle input destination already exists: $destination"
}

probe() {
    mkdir -- "$stage/probe-home"
    local linux=$workspace/node-inputs/Linux-x86_64/gobby-node
    chmod 0755 "$linux/gdaemon" "$linux/gcode" "$linux/ghook"
    local binary
    local identity actual info contract
    identity=$(schema_identity "$linux/gdaemon" schema version --json) || fail 'Invalid gdaemon schema identity'
    for binary in gcode ghook; do
        actual=$(schema_identity "$linux/$binary" schema-identity --json) || fail "Invalid $binary schema identity"
        [[ $actual == "$identity" ]] || fail "$binary schema identity differs from gdaemon"
    done
    info=$(run_probe "$linux/gdaemon" node release-info --json) || fail 'Cannot read gdaemon release-info'
    contract=$(jq -esr --arg tag "$tag" '
        select(length == 1) | .[0] | select(("gdaemon-v" + .release) == $tag) | .contract
        | select(type == "number" and . >= 0 and floor == .)
    ' <<< "$info") || fail "Invalid gdaemon release-info for $tag"
    printf '%s\n' "$contract"
}

seal() {
    [[ -n $signing_key ]] || fail 'GOBBY_RELEASE_SIGNING_KEY is required'
    local inputs=$workspace/node-inputs
    local prepared=$stage/prepared.json
    local manifest=$stage/node-release.json
    local contract=${NODE_BUNDLE_CONTRACT:-}
    [[ $contract =~ ^(0|[1-9][0-9]*)$ ]] || fail "Invalid probed node contract for $tag"
    cp -- "$inputs/node-release.json" "$prepared"
    local digest
    digest=$(sha256sum < "$prepared")
    [[ ${digest%% *} == "${NODE_BUNDLE_MANIFEST_SHA256:-}" ]] \
        || fail "Prepared node manifest checksum mismatch for $tag"
    jq -es --arg tag "$tag" --argjson contract "$contract" '
        select(length == 1) | .[0] | select(("gdaemon-v" + .release) == $tag)
        | .contract = $contract
    ' "$prepared" > "$manifest" || fail "Bundle manifest does not match $tag"

    local label binary payload expected archive
    for label in "${labels[@]}"; do
        payload=$stage/$label/gobby-node
        mkdir -p -- "$payload"
        for binary in "${binaries[@]}"; do
            expected=$(jq -er --arg target "$label" --arg binary "$binary" \
                '.members[$target][$binary] | select(test("^[0-9a-f]{64}$"))' "$manifest") \
                || fail "Invalid prepared checksum for $label/$binary"
            cp -- "$inputs/$label/gobby-node/$binary" "$payload/$binary"
            digest=$(sha256sum < "$payload/$binary")
            [[ ${digest%% *} == "$expected" ]] || fail "SHA-256 mismatch for prepared $label/$binary"
            chmod 0755 "$payload/$binary"
        done
    done

    GOBBY_RELEASE_SIGNING_KEY=$signing_key "$script_dir/sign_release.sh" file "$manifest"
    unset signing_key
    verify_signature "$manifest" || fail 'Node manifest signing key differs from the release public key'

    local -a outputs=("$manifest" "$manifest.sig")
    for label in "${labels[@]}"; do
        cp -- "$manifest" "$manifest.sig" "$stage/$label/gobby-node/"
        chmod 0644 "$stage/$label/gobby-node/node-release.json" "$stage/$label/gobby-node/node-release.json.sig"
        archive=$stage/gobby-node-$label.tar.gz
        tar -czf "$archive" -C "$stage/$label" gobby-node
        outputs+=("$archive")
    done
    mv -- "${outputs[@]}" "$workspace/"
}

main() {
    [[ $# -eq 3 && $2 == --tag && ($1 == prepare || $1 == probe || $1 == seal) ]] \
        || fail 'Usage: node_bundle.sh <prepare|probe|seal> --tag gdaemon-v<version>'
    local mode=$1 tag=$3
    local signing_key=${GOBBY_RELEASE_SIGNING_KEY:-}
    unset GOBBY_RELEASE_SIGNING_KEY

    local script_dir repo_root
    script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
    repo_root=$(cd -- "$script_dir/../.." && pwd)
    local public_key=$repo_root/crates/gdaemon/assets/release-signing.pub
    local workspace=$PWD
    stage=$(mktemp -d "$workspace/.node-bundle.XXXXXXXX")
    trap 'rm -rf -- "$stage"' EXIT
    trap 'exit 1' HUP INT TERM
    local -a labels=(Darwin-arm64 Darwin-x86_64 Linux-x86_64 Linux-aarch64)
    local -a binaries=(gobby gdaemon gcode ghook gmcp gterm)
    "$mode"
}

main "$@"
