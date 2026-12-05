# Keys that draw nothing (tty echo off, input thrown away), on a throwaway
# tmux server: the app waits for echoes that never come.
exec tmux "$@" -L svbench-silent -f /dev/null new-session -A -s silent sh -c 'stty -echo; printf "\033[?25l"; exec cat >/dev/null'
