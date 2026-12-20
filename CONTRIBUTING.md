# Contributing to Parallax

Thanks for helping. Parallax is source-available under the [PolyForm Noncommercial License 1.0.0](LICENSE). Please read the whole of this file, including the contributor license grant below, before you open a pull request.

## Set up

Requirements: Node.js 20+, a stable Rust toolchain, and the [Tauri 2 prerequisites](https://tauri.app/start/prerequisites/) for your OS. Windows 10/11 is the primary platform.

```sh
npm install
npm run tauri dev      # the app, with hot reload
npm run dev            # UI only, in a browser, with a mock fixture
```

## Make a change

1. Fork the repository and create a branch from `main`, named for the change (`fix/…`, `feat/…`, `docs/…`).
2. Keep each pull request to one change. Add or update tests for behaviour you change.
3. UI work follows [DESIGN.md](DESIGN.md).
4. Do not edit `vault/`; the maintainer updates it after merge.

## Check it

Run these before opening a pull request. All of them must pass:

```sh
cd src-tauri
cargo test
cargo clippy --all-targets -- -D warnings
cd ..
npm run typecheck
npm run build
```

## Open a pull request

Describe what changed and why, link the issue it closes (`Closes #123`), and list how you verified it. By opening a pull request you agree to the contributor license grant below.

## Contributor License Agreement (Inbound IP Grant)

This is a license agreement, not only a Developer Certificate of Origin. In plain English:

1. **You keep your copyright.** You retain copyright to your contribution. Nothing here transfers ownership of it to anyone.
2. **You grant a license to the maintainer.** By submitting a pull request, issue patch or any other contribution to this repository, you grant **Blianokoji** a **perpetual, worldwide, non-exclusive, irrevocable, royalty-free, sublicensable** license to use, copy, modify, distribute, sublicense and **relicense** your contribution, as part of Parallax or otherwise, under `PolyForm-Noncommercial-1.0.0` **or under any other license, including commercial or proprietary licenses**.
3. **Patents.** To the extent your contribution includes anything you hold a patent on, you grant Blianokoji and recipients of Parallax a perpetual, worldwide, irrevocable, royalty-free license under those patents to make, use, sell and distribute the contribution as part of Parallax.
4. **You have the right to grant this.** You confirm that the contribution is your own original work, or that you have the rights needed to grant this license (for example, your employer has agreed), and that it does not knowingly infringe anyone else's rights.
5. **No obligation.** Blianokoji is not required to use or merge your contribution. Contributions are provided "as is", without warranty.

If you cannot agree to these terms, please do not submit a contribution. Open an issue to discuss it instead.
