#!/bin/sh
set -eu

request_id() {
    printf '%s\n' "$1" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p'
}

while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"session-1"}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/prompt"'*)
            prompt_id=$(request_id "$frame")
            printf '%s\n' '{"jsonrpc":"2.0","id":401,"method":"session/request_permission","params":{"sessionId":"session-1","toolCall":{"toolCallId":"read-1","name":"Read","kind":"read","rawInput":{"path":"original.txt"}},"options":[{"optionId":"always","kind":"allow_always","name":"Always"},{"optionId":"once","kind":"allow_once","name":"Once"}]}}'
            IFS= read -r reply
            printf '%s\n' "$reply" > "$1"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$prompt_id"
            ;;
    esac
done
