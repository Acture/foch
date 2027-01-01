# foch-plugin-sdk

The ABI contract between a native EU4 plugin and Foch's in-game host, as a
small crate without dependencies.

A plugin is a Windows x64 DLL that Foch's host loads into `eu4.exe` for one
launch. It exports exactly one function, `foch_plugin_get_api`, and receives
the host's services through a `FochHostApi` table of its own.
`foch-plugin-sdk` carries that contract: the `FochHostApi` and
`FochPluginApi` tables, the status and string types, and the constants that
belong with them.

- `include/foch_plugin.h` is the normative C definition. The Rust types mirror
  it field for field, so a Rust plugin and the Rust host share one layout.
- The crate is `#![no_std]` and has no dependencies, so a plugin can depend on
  it from crates.io and build on its own, outside the Foch workspace.
- The ABI version (`ABI_MAJOR` and `ABI_MINOR`, currently 0.1) is the interface
  contract. It moves independently of the crate version.

## Using it

```toml
[dependencies]
foch-plugin-sdk = "0.0.3"
```

A plugin can accept several SDK releases with
`foch-plugin-sdk = ">=0.0.3, <0.1"`. Cargo can still resolve two different
0.0.x versions in one build. If the plugin shares Rust SDK types with
`foch-runtime`, pin the same SDK version as the runtime.

A plugin builds a `cdylib` and hands the host its API table:

```rust
use foch_plugin_sdk::{
	ABI_MAJOR, ABI_MINOR, FochHostApi, FochPluginApi, FochStatus, FochStr, result, state,
};

static API: FochPluginApi = FochPluginApi {
	size: std::mem::size_of::<FochPluginApi>() as u32,
	abi_major: ABI_MAJOR,
	abi_minor: ABI_MINOR,
	caps: 0,
	init,
	status,
	config_changed: None,
	set_enabled: None,
	shutdown: None,
};

unsafe extern "C" fn init(_host: *const FochHostApi) -> i32 {
	result::OK
}

unsafe extern "C" fn status(out: *mut FochStatus) {
	let mut value = FochStatus::new(state::ACTIVE);
	value.detail = FochStr::from_str("ready");
	unsafe { out.write(value) };
}

/// # Safety
/// The caller follows the Foch SDK ABI and retains no mutable table references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn foch_plugin_get_api(host_abi_major: u32) -> *const FochPluginApi {
	if host_abi_major == ABI_MAJOR {
		&API
	} else {
		std::ptr::null()
	}
}
```

A null pointer from `foch_plugin_get_api` tells the host that the plugin does
not match its ABI. The header states the remaining rules in full; the short
version is:

- Versioned structs start with `size`. A minor version only appends fields, so
  read a field only when `size` covers it. A different major version is never
  loaded.
- Strings are UTF-8 with an explicit length and need no NUL terminator.
  Memory is never freed across the boundary: the host owns what it hands out,
  the plugin owns what it returns.
- `foch_plugin_get_api` has no side effects, and the host never calls into the
  plugin from `DllMain`.

## License

`foch-plugin-sdk` is licensed under `MIT OR Apache-2.0`; the texts are
`LICENSE-MIT` and `LICENSE-APACHE`. The rest of Foch, including the plugin
host and the command-line program, stays under `AGPL-3.0-only`. This crate
contains no other Foch code.
