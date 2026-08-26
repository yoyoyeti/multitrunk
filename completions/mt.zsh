# mt (multitrunk) zsh completion + fzf task picker
#
# Install: add to ~/.zshrc, pointing at this file in your mt checkout:
#     source /path/to/mt/completions/mt.zsh
#
# Provides:
#   - static subcommand/flag completion (from `mt completion zsh`)
#   - task-name completion for the <task> argument (from `mt __tasks`)
#   - Alt-t: fzf picker that inserts a task name (needs fzf)

# 1. Custom completer for the <task> positional — real task names from `mt
#    __tasks`. Defined before the eval below so the rewritten script can name it.
_mt_tasks() {
  local -a tasks
  tasks=(${(f)"$(mt __tasks 2>/dev/null)"})
  compadd -a tasks
}

# 2. Load clap's generated static completion, but repoint the <task> positional
#    at _mt_tasks. clap hard-codes the action inline as `:task:_default` (plain
#    file completion) — a `zstyle ... completer` override can't change an inline
#    action, so we rewrite it in the generated script before eval'ing it. The
#    `[^:]*` keeps clap's " -- Task name…" help text (which has no colon) intact.
if command -v mt >/dev/null 2>&1; then
  eval "$(mt completion zsh | sed -E "s/(:task[^:]*):_default/\1:_mt_tasks/g")"
fi

# 3. Alt-t: pick a task with fzf and insert it on the command line.
if command -v fzf >/dev/null 2>&1; then
  _mt_fzf_task() {
    local task
    task="$(mt __tasks 2>/dev/null | fzf --height 40% --reverse --prompt='mt task> ')"
    if [[ -n "$task" ]]; then
      LBUFFER+="$task"
    fi
    zle reset-prompt
  }
  zle -N _mt_fzf_task
  bindkey '^[t' _mt_fzf_task   # Alt-t
fi
