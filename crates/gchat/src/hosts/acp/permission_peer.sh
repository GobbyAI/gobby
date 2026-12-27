#!/bin/sh
set -eu

permission_options='{"optionId":"always","kind":"allow_always","name":"Always"}'
if [ "$2" = once ]; then
    permission_options="$permission_options"',{"optionId":"once","kind":"allow_once","name":"Once"}'
fi

request_id() {
    printf '%s\n' "$1" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p'
}

call_number=0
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
            call_number=$((call_number + 1))
            printf '{"jsonrpc":"2.0","id":%s,"method":"session/request_permission","params":{"sessionId":"session-1","toolCall":{"toolCallId":"read-%s","name":"Read","kind":"read","rawInput":{"path":"original.txt"}},"options":[%s]}}\n' "$((400 + call_number))" "$call_number" "$permission_options"
            IFS= read -r reply
            printf '%s\n' "$reply" >> "$1"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$prompt_id"
            ;;
        *'"id":4'[0-9][0-9]','*|*'"id":4'[0-9][0-9]'}'*)
            printf '%s\n' "$frame" >> "$1"
            ;;
    esac
done
