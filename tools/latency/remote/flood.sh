# The echo pane on top, a pane flooding base64 below (throwaway tmux server).
# Arguments go to tmux first ("-C": a control-mode client).
exec tmux "$@" -L svbench-flood -f /dev/null new-session -A -s flood "sh /tmp/svanterm-bench/cat.sh" \; split-window -v "base64 /dev/urandom" \; select-pane -t 0
