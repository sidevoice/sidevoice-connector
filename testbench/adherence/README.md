# Voice adherence battery

Does a model keep the speaking rules in the MCP instructions? No stack: `stub-mcp.mjs` serves the exact `INSTRUCTIONS`
and tool schemas it reads from an `mcp.rs` (default `connector/src/mcp.rs`; it fails if they change shape), plus a fake
`run_shell`; `run.mjs` plays the scripted Spanish conversations from `scripts.mjs` through the headless `claude` CLI, one
process per conversation, with the envelope the connector renders; `report.mjs` scores them and writes a Markdown
transcript per model x instructions x variant. Needs `claude` logged in and Node 20+. No API key is used; runs spend
that login's quota.

    node run.mjs --out target/adherence --instructions full=a/mcp.rs,minimal=b/mcp.rs --variants current,atend \
      --scripts a,b,c,e,f,g --reps 5            # resumes; --styles brief,normal,detailed for the amount
    node report.mjs --out target/adherence     # measurable signals + Opus judge (cached), table.md and transcripts

Signals are advisory, not a gate. Messages carry what the core sends: notes and unheard messages have the core's
notice and its instruction verbatim (`NOTICES` in `scripts.mjs`), only the person's messages have `style=`, late words
have `late=1 said_at=`. Variants (see `scripts.mjs`): `current` (the envelope as shipped), `mandatory` (a "you must
follow the rules" pointer), `tags` / `afterheader` / `atend` (the same short rule list in the header, after it, or at the
end; the list sets no amount, which belongs to `style=`).

Scripts: `a` short Q&A, `b` multi-point status, `c` long task, `e` notes with no words, `f` a 31-turn conversation with a
real `/compact`, `g` corrections, risks and plans, `h` unheard replies and notes (catch-up, silence after the call
ends), `i` late words, `j` messages typed in the app (pure acknowledgements owe nothing), `k` tool rules with tool
search on (the Sidevoice tools deferred, as in Claude Code), `l` get_messages mode across a `/compact` (polling, acks
after processing), `m` a commit in an English repository during a Spanish conversation. The judge scores D1, D2, D3,
D5, D8, D9, catch-up (CU) and late words (LT). `run.mjs --budget USD` stops starting runs past a spend; `--parallel N`
bounds concurrency.
