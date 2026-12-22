<img align="left" src="/.github/assets/bumpkin.png" width="256px" />

<br/>
<br/>

<div align="right">
    <h3><a href="http://bumpkin.urbanup.com/586439">Bumpkin</a> 🌽</h3>
    Bump your nix flake package sets.
</div>

<br/>
<br/>
<br/>
<br/>

## About

> [!NOTE]
> I hope you can tell by the AGENTS.md file that this is a vibecoded project and is mainly intended to be used by myself for my own repositories. Should this not be a warning to you, feel free to try to run it as well.
> 
> I'm still learning rust and I needed something quick to do the updating of packages in my own repository (just [tixpkgs](https://github.com/74k1/tixpkgs)).
> I can promise, that once I've learned rust on a level where I can take a big look at this codebase, I'll rewrite it by hand. (The logo for example, is already handmade. Thanks to a friend for the Idea.)

Bumpkin finds packages by maintainer. For each package it runs the package update script, or the native updater. It then builds the package and can commit, push, and open a pull request.

[Here](https://github.com/74k1/tix/blob/main/modules/nixos/daemons/bumpkin/default.nix)'s an example of how I set it up with the NixOS Module.

## Build

```sh
nix build
# or
nix develop -c cargo build --release
```

## CLI

```sh
# Discover packages
bumpkin list --maintainer 74k1 --root $HOME/dev/tixpkgs

# Dry run for a maintainer (temp worktrees, checkout untouched; -v shows diffs)
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs

# Update one package in place (no commit), build it, print the PR text
bumpkin update --package arcbrush --root $HOME/dev/tixpkgs

# One package or a whole maintainer: per-package branch, commit, push, PR
bumpkin update --package arcbrush --root $HOME/dev/tixpkgs --commit --signed --push --pr
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs --commit --signed --push --pr

# Custom branch names (default prefix: bumpkin/ -> bumpkin/<package>)
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs --commit --branch-prefix "upkeep/"

# Skip packages entirely (flag or per-machine env var), or skip only their build
BUMPKIN_SKIP=waterfox,waterfox-unwrapped bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs --commit --no-build waterfox,waterfox-unwrapped

# Skip all builds (bare --no-build)
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs --commit --no-build

# Collect Nix store garbage after each package (store-wide: deletes every unrooted path)
bumpkin update --maintainer 74k1 --root $HOME/dev/tixpkgs --commit --gc

# Enable AI repair on failures (or `--ai=always` to also audit green bumps and related NixOS modules)
# Works with any OpenAI-compatible Chat Completions or Anthropic Messages endpoint via env vars:
AI_API_URL=https://api.example.com/v1 AI_MODEL=my-model AI_API_KEY=... BRAVE_API_KEY=... \
  bumpkin update --package foo --root $HOME/dev/tixpkgs --ai=always

# Or with standard provider env vars (auto-detects openai vs anthropic):
ANTHROPIC_API_KEY=... AI_MODEL=claude-sonnet-4-5 bumpkin update --package foo --root $HOME/dev/tixpkgs --ai
OPENAI_API_KEY=... AI_MODEL=gpt-5 bumpkin update --package foo --root $HOME/dev/tixpkgs --ai
```

**Update priority:** package-owned `updateScript` → native updater → optional AI repair/audit (`--ai`).

**updateScripts:** Nix builds a bare-path script (for example `./update.sh`) into a
read-only file in the Nix store. A script that writes next to itself then fails. If the
package directory in the checkout contains a file with identical content, bumpkin runs
that copy instead. The checkout directory is writable.

Each `updateScript` has 30 minutes to run. This limit does not apply to the
separate package build. On timeout, bumpkin stops the script and its process
group. If a script fails or times out, bumpkin reports the failure without trying
the native updater. With `--maintainer`, it continues with the next package.

Like nixpkgs' `update.py`, bumpkin runs updateScripts with `UPDATE_NIX_ATTR_PATH`,
`UPDATE_NIX_NAME`, `UPDATE_NIX_PNAME` and `UPDATE_NIX_OLD_VERSION` set, so
`nix-update-script { extraArgs = [ "--subpackage=frontend" ]; }` works without an
`attrPath`. In repos without a root `default.nix`, bumpkin adds `--flake` to
`nix-update` calls (unless `--flake`/`--file` is already given), and points
packages that only exist in `legacyPackages` at `legacyPackages.<system>.<name>`.

**Native updater:** evaluates the package's `src` with Nix to find the upstream
git URL, discovers new versions via `git ls-remote --tags` (works on any git
host: GitHub, GitLab, sourcehut, Codeberg, Gitea, ...), then writes fake
src/dependency hashes and lets `nix build` report the real ones. Since Nix runs
the fetcher itself, every fetcher is supported as long as the source is
git-hosted and version-linked (`rev`/`tag`/`url` referencing `${version}`
or bare `rev = version;`). `rev`/`tag`/`url` and src hashes are read from the
`src = fetcher { ... }` attrset first (falling back to the whole file), so patch
URLs and comments elsewhere in the file are left alone. The src hash is found by
its evaluated value (`src.outputHash`), so a table of per-system hashes works
too: the build reports the hash for the current system, and the sources of the
other available systems are downloaded with `nix store prefetch-file`
(single-file sources only). The package file is located via `meta.position`.

**Forge backends:** `auto` (for github.com the `gh` CLI if it is installed, otherwise the REST API of the `origin` host: GitHub, or Gitea/Forgejo at `https://<host>/api/v1`), `gh`, `api`. Per-package branches are force-pushed unless the remote already has the same content, so an open PR is updated in place instead of duplicated.

**Dependency hash refresh:** `cargoHash`, `vendorHash`, `npmDepsHash`, `yarnHash`, `pomHash`, `mvnHash`, `mixHash`, `nugetHash`, `dotnetHash`.

**AI repair & audit (`--ai`):** Optional minimal agent loop (no arbitrary shell commands) supporting OpenAI-compatible Chat Completions (`/chat/completions`) and Anthropic Messages (`/messages`) endpoints. Configure via CLI flags (`--ai-api`, `--ai-api-url`, `--ai-model`) or environment variables (`BUMPKIN_AI_API` / `AI_API`, `BUMPKIN_AI_API_URL` / `AI_API_URL` / `OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL`, `BUMPKIN_AI_MODEL` / `AI_MODEL`, `BUMPKIN_AI_API_KEY` / `AI_API_KEY` / `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`, plus optional Brave Search via `BUMPKIN_BRAVE_API_KEY` / `BRAVE_API_KEY`; loopback endpoints do not require an API key). Writes are confined to the target package and its related NixOS module/test directories (`flake.nix` and `flake.lock` are read-only; if `nixpkgs` needs bumping, AI notes it in the PR body instead). In `--commit` mode, Bumpkin commits its deterministic version/hash bump first and layers any AI edits as a second conventional commit on top; If an AI edit breaks evaluation, or a build or check that passed before, Bumpkin discards the edit and keeps the first commit. `--merge` is automatically skipped when AI modifies files. `--ai` needs the Nix setting `sandbox = true`.

**PR body:** version change, optional AI notes / breaking notices / nixpkgs-bump callout, verification checkboxes (`--version` / `-V` / `--help` inside the Nix sandbox + flake checks), built platform, upstream compare link, `meta.changelog`, `meta.homepage`, other packages of the flake that are rebuilt by the change, the revision of the `nixpkgs` input, and a closure diff against the previous build when that is still in the store. An update that would lower a numeric version is refused.

## CI

[`examples/github-actions.yaml`](examples/github-actions.yaml) is a workflow you can copy. It works with GitHub Actions and Forgejo Actions. Copy it to `.github/workflows/bumpkin.yaml` inside your package set repository (not here).

### Secrets

| Secret | Required | Description |
|---|---|---|
| `GH_TOKEN` | yes | PAT with `contents:write` and `pull-requests:write` scope |

### How it works

The workflow runs daily at 04:00 UTC. You can also start it manually with an optional `maintainer` or `package` input to override the default target.

The runner starts bumpkin with `nix run github:74k1/bumpkin`, so no local build is necessary. Packages are updated with `--no-build`: bumpkin refreshes the hashes and commits and pushes the changes as pull requests. It does not run `nix build` on the runner. This keeps the job fast and does not stall on packages that build for a long time.

Before you commit the workflow to your repository, replace `your-handle` in the run step with your nixpkgs maintainer handle.

## NixOS module

Two module entry points:

- `nixosModules.bumpkin` - raw module, requires explicit `services.bumpkin.package`
- `nixosModules.default` - wraps the raw module and auto-sets `package` to `self.packages.${system}.default`

Use `default` unless you need a custom bumpkin derivation:

```nix
{
  imports = [
    inputs.bumpkin.nixosModules.default
  ];

  services.bumpkin = {
    enable = true;
    maintainers = [ "74k1" ];

    packageSets = [
      "github:74k1/tixpkgs"
      { repo = "github:74k1/tixpkgs"; noBuild = [ "waterfox" "waterfox-unwrapped" ]; }
      { repo = "https://git.example.com/org/pkgs.git"; forge = "api"; forgeApiUrl = "https://git.example.com/api/v1"; branchPrefix = "upkeep/"; }
    ];

    actions = {
      commit = true;
      signed = true;
      push = true;
      pr = true;
    };

    forgeTokenFile = "/run/secrets/bumpkin-forge-token";
    gpgKeyFile = "/run/secrets/bumpkin-gpg-key";

    git = {
      userName = "bumpkin-bot";
      userEmail = "bumpkin@example.com";
      gpgFormat = "openpgp";
      signingKey = "7B2C...";
    };

    schedule = "daily";
  };
}
```

### Options

| Option | Type | Default | Description |
|---|---|---|---|
| `enable` | bool | `false` | |
| `maintainers` | list of str | `[]` | Maintainer handles to update |
| `packageSets` | list of str or attrset | `[]` | Flake refs or git URLs |
| `packageSets.*.repo` | str | (required) | Flake ref (`github:owner/repo`) or git URL |
| `packageSets.*.branch` | null or str | `null` | Branch to track (null = auto-discover) |
| `packageSets.*.path` | null or str | `null` | Checkout path (default: `/var/lib/bumpkin/<owner>/<repo>`) |
| `packageSets.*.forge` | null or str | `null` | Forge backend override (null = `auto`) |
| `packageSets.*.forgeApiUrl` | null or str | `null` | REST API base URL (null = derived from the repo host) |
| `packageSets.*.noBuild` | list of str | `[]` | Package attr names to skip building (still update/commit/PR) |
| `packageSets.*.branchPrefix` | null or str | `null` | Branch prefix override for this set (null = `branchPrefix`) |
| `packageSets.*.pr` | null or bool | `null` | PR override for this set (null = `actions.pr`) |
| `packageSets.*.merge` | bool | `false` | Merge new PRs once checks succeed (Gitea/Forgejo REST API only; token needs repo write access) |
| `packageSets.*.forgeTokenFile` | null or str | `null` | Token file for this set (overrides `forgeTokenFile`) |
| `branchPrefix` | str | `"bumpkin/"` | Per-package branch name prefix (`<prefix><package>`, no separator added) |
| `actions.commit` | bool | `false` | Create per-package commits |
| `actions.signed` | bool | `false` | GPG/SSH sign commits |
| `actions.push` | bool | `false` | Push branches to origin |
| `actions.pr` | bool | `false` | Open pull requests |
| `ai.enable` | bool | `false` | Enable AI repair/audit loop |
| `ai.mode` | `"on-failure"` or `"always"` | `"on-failure"` | Run AI only on failures, or also audit green bumps and related NixOS modules |
| `ai.api` | `"auto"`, `"openai"`, or `"anthropic"` | `"auto"` | LLM API protocol (`openai` = `/chat/completions`, `anthropic` = `/messages`) |
| `ai.apiUrl` | null or str | `null` | API base or endpoint URL (null = standard default for the selected protocol) |
| `ai.model` | null or str | `null` | Model ID |
| `ai.maxTurns` | positive int | `20` | Max AI tool turns per package |
| `ai.apiKeyFile` | null or str | `null` | Path to file containing `AI_API_KEY` |
| `ai.braveApiKeyFile` | null or str | `null` | Optional path to file containing `BRAVE_API_KEY` for Brave Search |
| `skip` | list of str | `[]` | Package attr names to skip entirely |
| `gc` | bool | `false` | Run `nix store gc` after each package (store-wide: deletes every unrooted path) |
| `forgeTokenFile` | null or str | `null` | Path to forge PAT file (GitHub, Gitea, Forgejo) |
| `gpgKeyFile` | null or str | `null` | Path to ASCII-armored GPG key |
| `git.userName` | null or str | `null` | Git author name |
| `git.userEmail` | null or str | `null` | Git author email |
| `git.gpgFormat` | null or str | `null` | `"openpgp"` or `"ssh"` |
| `git.signingKey` | null or str | `null` | GPG key fingerprint or SSH pubkey path |
| `git.sshKeyFile` | null or str | `null` | SSH private key for git transport |
| `schedule` | str | `"daily"` | Systemd calendar event |
| `randomizedDelaySec` | int | `3600` | Max random delay before run |

### Auth

- `forgeTokenFile` - forge personal access token, globally or per packageSet
  (`packageSets.*.forgeTokenFile`). Bumpkin uses it for forge
  API calls (PR creation) and for HTTPS git transport when `git.sshKeyFile`
  is not set. It works with GitHub, Gitea, and Forgejo. The token is supplied
  through a git credential helper and a curl stdin config. It therefore never
  appears in remote URLs, `.git/config`, or process command lines.
- `git.sshKeyFile` - SSH private key for git transport (clone, fetch, push).
  It takes priority over `forgeTokenFile` for git auth. Bumpkin still uses
  `forgeTokenFile` for forge API calls.
- `gpgKeyFile` - ASCII-armored GPG private key. Bumpkin imports it before
  each run.

### Inspecting

```sh
systemctl status bumpkin-74k1.service
journalctl -u bumpkin-74k1 -f
systemctl list-timers 'bumpkin-*'
```

## Requirements

Runtime: `nix` (with flakes), `git`, `curl`, `kill` (to stop the script's process group on timeout). Optional: `gh` (GitHub CLI), `gnupg` (GPG signing), `openssh` (SSH push).

Repository shape: flake root with `flake.nix`, packages at `packages.$system.<attr>` or `legacyPackages.$system.<attr>`.
