# A narrow echo pane with a pane flooding base64 right beside it, inside the
# probe's capture area (throwaway tmux server).
# Arguments go to tmux first ("-C": a control-mode client).
exec tmux "$@" -L svbench-flood -f /dev/null new-session -A -s flood "sh /tmp/svanterm-bench/cat.sh" \; split-window -h -l 92% "base64 /dev/urandom" \; select-pane -t 0
