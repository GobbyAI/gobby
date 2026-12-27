#!/bin/sh
# Local JSON-RPC fixture. The host runs only this executable in these tests.
wire="$0.wire"
root="${0%/*}"
printf 'start\n' >> "$wire"
if [ "${PATH+x}" = x ]; then printf 'fixture-env PATH\n' >> "$wire"; fi
if [ "${HOME:-}" = /fixture-home ]; then printf 'fixture-env HOME\n' >> "$wire"; fi
if [ "${CODEX_HOME:-}" = /fixture-codex-home ]; then printf 'fixture-env CODEX_HOME\n' >> "$wire"; fi
if [ "${FIXTURE_PARENT_ONLY+x}" = x ]; then printf 'fixture-env FIXTURE_PARENT_ONLY\n' >> "$wire"; fi
if [ "${GOBBY_AGENT_API_TOKEN+x}" = x ]; then printf 'fixture-env GOBBY_AGENT_API_TOKEN\n' >> "$wire"; fi
trap 'printf "stop\n" >> "$wire"' EXIT
trap 'exit 0' TERM

reply() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"
}

event() {
    printf '{"jsonrpc":"2.0","method":"%s","params":%s}\n' "$1" "$2"
}

read_response() {
    IFS= read -r response || exit 1
    printf '%s\n' "$response" >> "$wire"
}

approval() {
    printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3"
    read_response
}

while IFS= read -r input; do
    printf '%s\n' "$input" >> "$wire"
    id=$(printf '%s\n' "$input" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$input" in
        *'"method":"initialize"'*) reply '{}' ;;
        *'"method":"model/list"'*)
            reply '{"data":[{"id":"fixture-model","model":"fixture-model"},{"id":"fixture-next-model","model":"fixture-next-model"}],"nextCursor":null}'
            ;;
        *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
            # BEFORE_THREAD_REPLY
            transcript=
            if [ -f "$root/sessions/fixture-transcript.jsonl" ]; then
                transcript=",\"path\":\"$root/sessions/fixture-transcript.jsonl\""
            fi
            sandbox='{"type":"workspaceWrite","networkAccess":false,"writableRoots":[]}'
            if [ "${fixture_strict_tmp:-}" = 1 ]; then
                sandbox='{"type":"workspaceWrite","networkAccess":false,"writableRoots":[],"excludeSlashTmp":true,"excludeTmpdirEnvVar":true}'
            fi
            if [ "${FIXTURE_WRAPPED:-}" = 1 ]; then
                sandbox='{"type":"dangerFullAccess"}'
            fi
            reply "{\"thread\":{\"id\":\"thread-a\"$transcript},\"cwd\":\"$root\",\"model\":\"fixture-model\",\"approvalPolicy\":\"on-request\",\"approvalsReviewer\":\"user\",\"sandbox\":$sandbox}"
            ;;
        *'"method":"turn/start"'*)
            # BEFORE_TURN_REPLY
            reply '{"turn":{"id":"TURN_ID","status":"inProgress"}}'
            # TURN_SCRIPT
            ;;
        *'"method":"turn/interrupt"'*) reply '{}' ;;
    esac
done
