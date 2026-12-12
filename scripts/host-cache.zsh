# Source after lane/agent-path.zsh. Keep admission ahead of the cache adapters.
typeset -g _citrus_cache_bin="$HOME/.local/lib/citrus/space-reclaim/bin"
path=("$_citrus_cache_bin" "${(@)path:#$_citrus_cache_bin}")
unset _citrus_cache_bin
if [[ -r "$HOME/.local/lib/citrus/lane/agent-path.zsh" ]]; then
    . "$HOME/.local/lib/citrus/lane/agent-path.zsh"
fi
