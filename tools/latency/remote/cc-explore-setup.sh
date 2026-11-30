# For ccexplore.ps1: a throwaway tmux server ($1, svbench-cc-*) with the
# user's tmux config, minus anything it would run (run-shell: cc-unstick acts
# on the real session), and with /bin/sh in every pane (zsh's rc attaches to
# the real session).
case "$1" in svbench-cc-*) ;; *) echo "bad name" >&2; exit 1 ;; esac
conf=/tmp/svanterm-bench/$1.conf
grep -v '^[[:space:]]*run-shell' "$HOME/.tmux.conf" > "$conf"
printf '%s\n' 'set -g default-shell /bin/sh' 'set -g default-command /bin/sh' >> "$conf"
tmux -L "$1" -f "$conf" new-session -d -s cc -x 200 -y 50 /bin/sh
