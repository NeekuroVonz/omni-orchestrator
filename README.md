# OmniOrchestrator

A desktop app for macOS and Windows that puts the AI agents already on your computer to work together. Describe a task, and it splits the task into steps, gives each step to a suitable agent, and shows the progress as a graph.

It runs on your computer. There is no account and no server of its own. The agents you enable still contact their own providers.

## Download

Get the installer from the [latest release](https://github.com/NeekuroVonz/omni-orchestrator/releases/latest). It works on Windows and on Macs with Apple silicon.

This is an early version and the app is not signed yet, so your system warns you the first time. The release page says how to continue.

## What it does

- **Finds your agents:** Claude Code, Antigravity, Codex, Gemini CLI and Ollama. Each keeps its own sign-in, and the app never reads their credentials.
- **Runs requests as steps:** independent steps run at the same time, and you can follow each one.
- **Remembers by namespace:** projects, business and personal notes stay separate, and a search never crosses between them.
- **Records meetings and spoken requests:** speech becomes text on your computer with Whisper, including Vietnamese and English.
- **Uses tools:** connect a browser (Playwright) or your own MCP servers. Every call needs your approval.
- **Learns skills:** an agent drafts a skill, you try it on a copy of your files, and it becomes active only after you approve that exact version.
- **Notices repeated work (off by default):** in the apps you choose, it notes which app is in use and what kind of control, never what you type.

## Safety

| Action | What happens |
|---|---|
| Reading in folders you allowed | Runs and is logged |
| Changing files in folders you allowed for writing | Runs, is logged, and can be undone |
| Deleting, other commands, tool calls, anything outside those folders | Waits for your approval. No answer means no |

API keys, tokens and passwords that the app recognizes are masked before it sends text to an agent or adds it to its database. Backups for undo keep exact copies of your files, on your computer only.

**Know the limits:** an agent is a separate program. The app controls how it starts and what it is sent, but not each step it takes or the files it opens itself. Agents run read-only unless you allow changes for a request.

## Build it

You need Node.js, stable Rust and CMake, plus:

- **macOS 14.6 or later:** Xcode Command Line Tools
- **Windows:** MSVC Build Tools, WebView2 and LLVM, with `LIBCLANG_PATH` set

```bash
npm install
npm run tauri dev      # run the app
npm run tauri build    # make installers in src-tauri/target/release/bundle/
```

[ARCHITECTURE.md](ARCHITECTURE.md) has the extra steps for Windows on ARM.

At least one agent must be installed and signed in. The Setup view shows what is ready. The speech and search models are optional and download from inside the app.

## Your data

Notes, runs, skills and models are in `~/.omni-orchestrator/`. Quit the app and delete that folder to remove them. The system keeps only small window settings elsewhere.

## Development

Run the checks from `src-tauri/`:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

- [ARCHITECTURE.md](ARCHITECTURE.md): how the modules fit together
- [CLAUDE.md](CLAUDE.md): security rules, coding standards and the database schema

Built with Tauri 2, Rust, React 19, TypeScript, Tailwind CSS 4 and SQLite.

## License

[MIT](LICENSE). The libraries in the app keep their own licenses, listed in [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt).
