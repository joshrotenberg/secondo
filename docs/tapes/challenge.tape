# secondo_challenge arguing against a plan given as text. The demo change is
# committed first so the plan is the only subject.
#
# Regenerate from the repository root (runs Claude Haiku):
#   cargo build --release && vhs docs/tapes/challenge.tape
Output "target/vhs-scratch-challenge.gif"

Set Shell bash
Set FontSize 14
Set Width 1400
Set Height 820
Set Padding 14
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms

Hide
Type 'export REPO=$PWD PATH="$PWD/target/release:$PATH"; unset NO_COLOR'
Enter
Type 'test "$(command -v secondo)" = "$REPO/target/release/secondo" || exit 1'
Enter
Type 'bash docs/tapes/demo-repo.sh /tmp/secondo-demo && cd /tmp/secondo-demo && git commit -qam "page_count" && clear'
Enter
Type "mcp-repl --no-history -- secondo serve"
Enter
Sleep 2s
Ctrl+L
Sleep 500ms
Show

Type 'secondo_challenge backend=claude model=haiku max_findings=2 subject={"text":"Cache every page() result in memory for an hour, keyed by page number"}'
Sleep 500ms
Enter
# Wait for the job line, not a fixed time. If the shell exited at the
# PATH check above, this times out and vhs fails.
Wait+Screen@120s /job j-[0-9a-f]+ on claude: completed/
Sleep 2s
Screenshot docs/media/challenge.png
Sleep 500ms
