# Echo what's typed, with the cursor hidden so only the echo changes pixels.
printf "\033[?25l"
exec cat
