# record: sessions of the real adapters, for the tests

`v2rec.mjs` drives an ACP v2 adapter through fixed scenarios and writes every message to `dev/testdata/transcripts/<agent>-v2/<scenario>.ndjson`: Claude's by default, Codex's with `AGENT=codex`. Those recordings are what the Rust core, both client SDKs and both kits are tested with.

```
cd dev/record
npm install                        # the Claude and Codex adapters and pi-acp, at the versions the recordings were made with
mkdir -p work                      # the scratch project the sessions run in; add a small package.json and tsconfig.json
node v2rec.mjs <scenario|all>      # a live, paid call per scenario (Haiku)
AGENT=codex node v2rec.mjs <scenario|all>   # the same with Codex, signed in already (GPT-6.1 Terra)
cd ../.. && dev/scripts/scrub-recordings.py dev/testdata/transcripts && just vectors
```

`v1rec.mjs` does the same for an adapter that speaks ACP v1, into `dev/testdata/adapters/<agent>-v1/`. As it stands it records Antigravity (`agy acp`, installed and signed in, on Gemini 3.8 Flash), or with `AGENT=opencode` OpenCode (`~/.opencode/bin/opencode acp`, signed in to OpenCode Go, on DeepSeek V4.1 Flash); `AGENT`, `COMMAND` and `MODEL` in the environment point it at another adapter. `just vectors` then writes what the translation makes of the recordings into `dev/testdata/transcripts/<agent>-v2/`.

```
node v1rec.mjs <scenario|all>      # a live turn or two per scenario
WORK=/an/empty/folder node v1rec.mjs plan   # outside this repository, when the agent may look around
cd ../.. && dev/scripts/scrub-recordings.py dev/testdata/adapters && just vectors
```

`v2rec.mjs` records on Haiku. Set `CLAUDE_CODE_EXECUTABLE` to the installed `claude` if the adapter should use that one instead of its own copy.

Always scrub before committing: a recording holds the paths, the account's plan and the commands of the machine it was made on. OpenCode lists the user's own skills among its commands: name them in `SCRUB_COMMANDS` (`SCRUB_COMMANDS=one,two dev/scripts/scrub-recordings.py …`). A folder given as `WORK` is not known to the scrubber: replace it with `--word <folder>=/work/probe`. Then review the diff in `dev/testdata/vectors`.

The conformance tests (`dev/conformance/config.example.json`) use the adapters installed here, so both run the same versions. `dev/watch/sources.json` names those versions as `current`.

This package uses npm and is not part of the pnpm workspace: it only exists to pin and install the adapters.
