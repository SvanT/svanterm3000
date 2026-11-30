# Full screens of dense, colored text for ~5 s (every row changes every
# frame), then stays open: for measuring memory after heavy redraws.
sleep 1
rows=$(tput lines); cols=$(tput cols)
awk -v rows="$rows" -v cols="$cols" 'BEGIN {
  s = "The quick brown fox jumps over the lazy dog 0123456789 {}[]()<>|=+-*/ ";
  while (length(s) < cols + 80) s = s s;
  for (f = 0; f < 300; f++) {
    printf "\033[H";
    for (r = 0; r < rows - 1; r++) printf "\033[3%dm%s\033[0m\r\n", (r + f) % 7 + 1, substr(s, (r + f) % 70 + 1, cols);
    fflush();
    system("sleep 0.01");
  }
}'
printf '\033[2J\033[H%s\n' "dense run done"
sleep 600
