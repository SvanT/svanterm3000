# For ccprobe.ps1: a throwaway tmux server ($1, svbench-cc-*) at 295x76 with
# an echo pane (%0) on top and, with "flood", base64 flooding the pane below
# (%1). Each run gets a new server name: restarting one is racy.
case "$1" in svbench-cc-*) ;; *) echo "bad name" >&2; exit 1 ;; esac
if [ "$2" = flood ]; then
  tmux -L "$1" -f /dev/null new-session -d -s cc -x 295 -y 76 "sh /tmp/svanterm-bench/cat.sh" \; split-window -v -t cc "base64 /dev/urandom" \; select-pane -t cc:0.0
else
  tmux -L "$1" -f /dev/null new-session -d -s cc -x 295 -y 76 "sh /tmp/svanterm-bench/cat.sh"
fi
