# For mem-panes.ps1: 6 windows of 3 panes side by side, each pane with
# 12,000 lines of history (throwaway tmux server, history-limit as a real
# config would have it). Arguments go to tmux first ("-C": a control-mode
# client).
s=svbench-many
if ! tmux -L $s has-session -t many 2>/dev/null; then
  tmux -L $s -f /dev/null start-server \; set -g history-limit 100000 \; new-session -d -s many -x 195 -y 56 "seq -f 'history line %g of pane 1' 1 12000; exec cat"
  for w in 0 1 2 3 4 5; do
    [ $w -gt 0 ] && tmux -L $s new-window -t many "seq -f 'history line %g' 1 12000; exec cat"
    tmux -L $s split-window -h -t many "seq -f 'history line %g' 1 12000; exec cat"
    tmux -L $s split-window -h -t many "seq -f 'history line %g' 1 12000; exec cat"
    tmux -L $s select-layout -t many even-horizontal
  done
  tmux -L $s select-window -t many:0
  sleep 1
fi
exec tmux "$@" -L $s attach -t many
