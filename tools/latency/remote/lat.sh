# An echo pane on a throwaway tmux server (never the user's own tmux).
# Arguments go to tmux first ("-C": a control-mode client).
exec tmux "$@" -L svbench-lat -f /dev/null new-session -A -s lat sh /tmp/svanterm-bench/cat.sh
