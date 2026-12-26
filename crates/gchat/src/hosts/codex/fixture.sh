#!/bin/sh
# Local JSON-RPC fixture. The host runs only this executable in these tests.
wire="$0.wire"
root="${0%/*}"
printf 'start\n' >> "$wire"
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
        *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
            # BEFORE_THREAD_REPLY
            reply "{\"thread\":{\"id\":\"thread-a\"},\"cwd\":\"$root\",\"model\":\"fixture-model\",\"approvalPolicy\":\"on-request\",\"approvalsReviewer\":\"user\",\"sandbox\":{\"type\":\"workspaceWrite\",\"networkAccess\":false,\"writableRoots\":[]}}"
            ;;
        *'"method":"turn/start"'*)
            # BEFORE_TURN_REPLY
            reply '{"turn":{"id":"TURN_ID","status":"inProgress"}}'
            # TURN_SCRIPT
            ;;
        *'"method":"turn/interrupt"'*) reply '{}' ;;
    esac
done
