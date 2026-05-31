# quotactl

`quotactl` is a small Rust CLI for checking usage limits across multiple Claude and ChatGPT accounts from one terminal.

It is intended for people who rotate between several paid accounts and need a quick view of which account has quota available.

## Status

This project uses provider endpoints that are not formal public quota APIs. They can change without notice. Expect occasional breakage.

## Features

- Add multiple Claude and ChatGPT accounts with OAuth.
- Show short-window and weekly usage where available.
- Show account identifiers so duplicate labels are still distinguishable.
- Show how long remains until a detected subscription expiry.
- Cache quota snapshots to avoid unnecessary refreshes.
- Install or uninstall the binary into `/usr/local/bin`.

## Install

Build from source:

```sh
cargo build --release
```

Install globally:

```sh
sudo target/release/quotactl install
```

Uninstall:

```sh
sudo quotactl uninstall
```

## Usage

Add accounts:

```sh
quotactl add anthropic --label claude-main
quotactl add openai --label chatgpt-main
```

Show the dashboard:

```sh
quotactl
```

Refresh cached usage:

```sh
quotactl refresh
```

List configured accounts:

```sh
quotactl list
```

Remove an account by label or id:

```sh
quotactl remove claude-main
```

## Example Output

```text
  ◆ quotactl  ·  4 accounts  ·  cached 2m ago

  ◆ Anthropic ────────────────────────────────────────────────────────────────

   claude-main       fp@example.com                  Max 5×          expires in 18d
     Window      Used                         Remaining      Reset
     5h          ███████░░░░░░░░░░░   38%     unknown left   3h 12m
     weekly      ███████████░░░░░░░   61%     unknown left   4d 8h

   claude-work       work@example.com                Pro             expiry unknown
     Window      Used                         Remaining      Reset
     5h          ████████████████░░   89%     unknown left   42m
     weekly      ██████░░░░░░░░░░░░   33%     unknown left   5d 1h

  ◆ OpenAI ───────────────────────────────────────────────────────────────────

   chatgpt-main      fp@example.com                  Plus            expires in 12d
     Window      Used                         Remaining      Reset
     messages    ███░░░░░░░░░░░░░░░   17%     66/80 left    2h 4m

   chatgpt-work      work@example.com                Pro             expires in 27d
     Window      Used                         Remaining      Reset
     messages    █████████░░░░░░░░░   50%     40/80 left    1h 19m

  quotactl refresh  to force sync  ·  quotactl add  to add account
```

## Data Storage

On Linux, `quotactl` stores data in:

```text
~/.config/quotactl/accounts.json
~/.cache/quotactl/snapshots.json
```

`accounts.json` contains OAuth access and refresh tokens. The program writes config and cache files with private Unix permissions:

```text
directories: 0700
files:       0600
```

This is still plaintext local storage. Do not sync this directory, commit it, or share it.

## Development

Run the checks used by CI:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

## License

`quotactl` is licensed under the GNU Affero General Public License v3.0 or later. See [LICENSE](LICENSE).
