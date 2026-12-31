# The web UI

The UI of [minobserve-server](../server), written in Rust with [Leptos](https://leptos.dev): counts,
simple graphs, log search, and metrics with PromQL.

`web/build.sh` builds it into `web/dist`, from where the build of the server takes it. It names the
wasm-bindgen version to install, if that is missing. A debug build of the server reads `web/dist`
from the disk, so that a changed UI needs no new server.

## Search

| Term | Finds records |
|---|---|
| `timeout` | with this word in a full text field |
| `time*` | with a word that starts like this |
| `"slow request"` | with these words |
| `level=error` | with this value; also `!=`, and `<`, `<=`, `>`, `>=` for numbers |
| `path="/a b"` | with this value, which has a space |
| `-debug`, `-level=info` | without it |

A record has to match all terms. There is no `OR`.

## Test

```sh
cd web && cargo test
```
