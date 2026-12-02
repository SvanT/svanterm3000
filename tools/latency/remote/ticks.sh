# For drop.ps1: a pane printing ',' every 250 ms, nothing else (throwaway tmux server).
# Arguments go to tmux first ("-C": a control-mode client).
exec tmux "$@" -L svbench-flood -f /dev/null new-session -A -s flood "while :; do printf ,; sleep 0.25; done"
