# Source after login PATH initialization and from .zshenv for non-login shells.
if [[ -n ${CODEX_THREAD_ID:-}${CLAUDECODE:-}${CLAUDE_CODE_ENTRYPOINT:-} ]]; then
    path=("$HOME/.local/lib/citrus/lane/agent-bin" "${(@)path:#$HOME/.local/lib/citrus/lane/agent-bin}")
fi
