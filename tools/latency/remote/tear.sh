# For tear.ps1: the whole screen switches between two dark backgrounds
# (#1a1a1a and #000000, like dimmed and active tmux panes) 4 times a second,
# each switch one synchronized update. No tmux.
printf '\033[?25l'
i=0
while :; do
  if [ $((i % 2)) -eq 0 ]; then c='\033[48;2;26;26;26m'; else c='\033[48;2;0;0;0m'; fi
  printf "\033[?2026h${c}\033[2J\033[H\033[?2026l"
  i=$((i + 1))
  sleep 0.25
done
