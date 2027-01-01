# The web UI

The UI of [minobserve-server](../server), written in Rust with [Leptos](https://leptos.dev): counts,
simple graphs, log search, and metrics with PromQL.

`web/build.sh` builds it into `web/dist`, from where the build of the server takes it. It names the
wasm-bindgen version to install, if that is missing. A debug build of the server reads `web/dist`
from the disk, so that a changed UI needs no new server.

The button *Theme* goes from the theme of the system to light, to dark, and back. The browser keeps the
choice.

## Search

| Term | Finds records |
|---|---|
| `timeout` | with this word in a full text field |
| `time*` | with a word that starts like this |
| `"slow request"` | with these words |
| `level=error` | with this value; also `!=`, and `<`, `<=`, `>`, `>=` for numbers |
| `path="/a b"` | with this value, which has a space |
| `-debug`, `-level=info` | without it |

The name of a field can have its original form, such as `User.Name=bob` for the field `user_name`. If no
record of the stream has the field, the UI says so. For text that looks like a field, put quotes around
all of it: `"user=bob"` finds records with both words.

A record has to match all terms. There is no `OR`.

## Test

```sh
cd web && cargo test
```
