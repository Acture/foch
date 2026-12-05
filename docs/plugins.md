# Gameplay plugins

Foch's core engine is gameplay-agnostic: it merges playsets, checks scripts, and
runs native DLL plugins inside an isolated `VERSION.dll` runtime layer. The
plugins listed here are separate products with their own repositories, releases,
and Workshop items. Foch provides the runtime, the package manager, and the
`[[plugins]]` discovery that lets a companion mod declare what it needs.

Every plugin has a stable plugin ID. `foch plugin enable` takes that ID, not the
repository name, and it is the same string a companion mod's `foch.toml` has to
declare.

## Dynamic Trade Blackhole

- **Plugin ID:** `Acture/eu4-dynamic-trade-blackhole`
- **Repository:** <https://github.com/Acture/eu4-dynamic-trade-blackhole>
- **Release:** `v0.0.1` (`eu4-dynamic-trade-blackhole-v0.0.1.zip`)

```sh
foch plugin install Acture/eu4-dynamic-trade-blackhole
foch plugin enable Acture/eu4-dynamic-trade-blackhole --playset default
foch plugin launch --playset default
```

Closes and reopens vanilla outgoing trade routes on the monthly economy tick,
so trade flows toward nodes that have purchasing power instead of the fixed
vanilla end nodes; transit and producer nodes earn role fees. It never touches
`common/tradenodes`, so it does not collide with other trade mods.

**Status:** verified end to end in 800-day real game sessions. The published
release manifest carries no explicit `id`, so Foch derives the stable identity
above from the manifest's `repository` field.

**Requirements:** Steam *Europa Universalis IV* `1.37.5`, Windows x64, the
`foch` CLI, and the Windows host DLL beside `foch.exe` (see
[foch-runtime-host](../src/packages/foch-runtime-host/README.md)).

## Tribute Adjust

- **Plugin ID:** `dev.foch.eu4-tribute-adjust`
- **Source:** in-tree at `mods/tribute-adjust` (`publish = false`)

```sh
cargo build --release -p foch-cli -p foch-runtime-host -p foch-eu4-tribute
cp target/release/foch_eu4_tribute.dll mods/tribute-adjust/
foch plugin import mods/tribute-adjust
foch plugin enable dev.foch.eu4-tribute-adjust --playset default
```

Scales the final monthly tribute and vassal income each subject nation pays to
its overlord by a configurable percentage (`0`–`200%`), per subject kind with
per-tag overrides, without editing `tribute_income_modifier` or
`vassal_income`. It ships a separate slider panel (`tribute-panel.exe`,
`Ctrl+Shift+T` in game).

**Status:** built from this checkout. The Workshop companion mod sources live
in `mods/tribute-adjust/workshop/`.

## Bilateral Peace

- **Plugin ID:** `io.github.acture.foch-peace`
- **Source:** in-tree at `src/packages/foch-plugin-peace` (`publish = false`)

```sh
cargo build -p foch-plugin-peace -p foch-runtime-host
foch plugin import <directory>
```

Keeps the native demand and concession drafts alive while the peace window
switches direction tabs, previews the combined bilateral deal, and submits the
mixed draft as a single merged, net-priced offer.

**Status:** experimental and unpublished. The crate is `publish = false`, and
the Workshop companion files under `src/packages/foch-plugin-peace/workshop/`
are drafts only — there is no published Workshop item or release package yet.

## Directed Pacts

- **Plugin IDs:** `dev.foch.directed-pacts`, plus the separate read-only
  `dev.foch.directed-pacts.roster-probe`
- **Source:** in-tree at `plugins/eu4-directed-pacts`

The gameplay entry refuses activation (`reason 201`): verified war access,
script dispatch, and campaign save integration are not connected, so
installing it creates no alliances and joins no wars. It ships an offline pact
library only.

The roster probe installs the monthly callback that reads war rosters. Its
`active` status means only that read diagnostic is installed; it never calls a
war-entry or flag-writing function.

## Read Decide (read-only diagnostic)

- **Plugin ID:** `dev.foch.read-decide`
- **Source:** in-tree at `plugins/eu4-read-decide`

Opt-in read-only GNN territory suggestions. The monthly probe never writes game
memory.

## Country Month (experimental)

- **Plugin ID:** `dev.foch.eu4-country-month`
- **Source:** in-tree at `src/plugins/eu4-country-month`

Relocates the daily active-country loop and runs per-country state updates on
a thread pool, replaying the monthly country loop on the game thread. It is
not a Cargo workspace member: it is built on Windows with MSVC through
`src/plugins/eu4-country-month/build.ps1`, which stages `eu4_country_month.dll`
next to `foch-plugin.toml` for `foch plugin import`.

**Status:** experimental. The offline host and fixture suite passes, but
end-to-end live-game soak testing and save-determinism comparisons have not
been recorded, so treat in-game behavior as unverified.

## Declaring a plugin from a companion mod

A Workshop companion mod carries a `foch.toml` with a `[[plugins]]` table. Bare
`foch` and `foch-desktop` discover it across the playset and offer a one-click
install when the declared plugin is missing or disabled. The declared `id` must
be the plugin's registered ID:

```toml
[[plugins]]
id = "Acture/eu4-dynamic-trade-blackhole"
repo = "Acture/eu4-dynamic-trade-blackhole"
game = "eu4"
game_versions = "=1.37.5"
required = true
```

See the [`foch.toml` project manifest reference](foch-project-manifest.md) for
the full field list and the validation rules.

## Honest boundaries

- Loading a DLL in the host, or passing offline PE export-table validation,
  does not by itself prove in-game gameplay correctness. Each plugin reports
  its own `active` / `refused` / `failed` state.
- Native plugins load only for Steam *Europa Universalis IV* `1.37.5` on
  Windows x64, and only through the isolated runtime layer: Steam's `eu4.exe`
  and your Workshop files stay read-only.
- While a native plugin is loaded, Steam Ironman achievements are unavailable.
- A published, installable plugin is not automatically a gameplay-verified
  plugin; read the status notes above before relying on one.
