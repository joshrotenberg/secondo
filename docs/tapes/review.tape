# secondo_review on an uncommitted change, called from mcp-repl.
#
# Regenerate from the repository root (runs a Claude Haiku review, so it
# needs a signed-in Claude Code CLI):
#   cargo build --release && vhs docs/tapes/review.tape
Output docs/media/review.gif

Set Shell bash
Set FontSize 14
Set Width 1400
Set Height 900
Set Padding 14
Set Theme "Catppuccin Mocha"
Set TypingSpeed 45ms

Hide
Type 'export REPO=$PWD PATH="$PWD/target/release:$PATH"; unset NO_COLOR'
Enter
Type 'test "$(command -v secondo)" = "$REPO/target/release/secondo" || exit 1'
Enter
Type "bash docs/tapes/demo-repo.sh /tmp/secondo-demo && cd /tmp/secondo-demo && clear"
Enter
Sleep 1.5s
Show

Type "git --no-pager diff"
Enter
Sleep 2.5s

Type "mcp-repl --no-history -- secondo serve"
Enter
Sleep 2s

Type "secondo_review backend=claude model=haiku"
Sleep 600ms
Enter
# Wait for the job line, not a fixed time. If the shell exited at the
# PATH check above, this times out and vhs fails.
Wait+Screen@120s /job j-[0-9a-f]+ on claude: completed/
Sleep 2s

Type "quit"
Enter
Sleep 1s
