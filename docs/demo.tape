# docs/demo.tape — record docs/demo.gif with VHS (https://github.com/charmbracelet/vhs)
# Render with: cargo build -p skillc-cli && vhs docs/demo.tape

Output docs/demo.gif

Set Shell bash
Set Theme "TokyoNight"
Set WindowBar Colorful
Set BorderRadius 12
Set Margin 20
Set MarginFill "#1a1b26"
Set Width 980
Set Height 760
Set FontSize 14
Set Padding 28
Set TypingSpeed 40ms
Set WaitTimeout 120s

# hide build and PATH setup so viewers only see the clean demo command
Hide
Type 'export PATH="$PWD/target/debug:$PATH"'
Enter
Type "cargo build -p skillc-cli"
Enter
Type 'printf "%s%s\n" "__VHS_" "READY__"'
Enter
Wait+Screen /__VHS_READY__/
Type "clear"
Enter
Sleep 500ms
Show

Type "skillc demo"
Enter
Wait+Screen /clean deopts:/

# hold the final frame so viewers can read Run 4 (timing) and Run 5 (deopt)
Sleep 4s
