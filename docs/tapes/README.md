# Recordings

The images in the top-level README are generated from the tapes here with
[vhs](https://github.com/charmbracelet/vhs). Build the release binary, then
run a tape from the repository root:

```bash
cargo build --release
vhs docs/tapes/review.tape
vhs docs/tapes/challenge.tape
```

| Tape | Produces |
| --- | --- |
| `review.tape` | `docs/media/review.gif` |
| `challenge.tape` | `docs/media/challenge.png` |

Both tapes call a real model (Claude Haiku), so they need a signed-in Claude
Code CLI and [mcp-repl](https://github.com/joshrotenberg/mcp-repl) on `PATH`.
The output differs from run to run; each tape waits up to 120 seconds for
the job to finish. Read the result before committing it.

Each tape runs `demo-repo.sh`, which recreates `/tmp/secondo-demo`: a git
repository with one file and an uncommitted change to it. Run the tapes one
at a time, since they share that directory.

The tapes put `target/release` first on `PATH` and exit the shell if
`secondo` resolves anywhere else; the `Wait` for the job line then times out
and vhs fails. vhs starts a login shell, which can put an installed copy in
`~/.cargo/bin` back in front of the build.

`Output` ending in `.png` makes vhs write a directory of frames, so
`challenge.tape` sends `Output` to a throwaway GIF under `target/` and keeps
only the `Screenshot`. A `Screenshot` on the last line writes nothing and vhs
still exits 0, so the tape ends with a `Sleep`.
