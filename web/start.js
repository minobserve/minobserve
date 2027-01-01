// The server lets the page run only scripts that are files, so this is not in the page.
import init from "./SCRIPT";

init({ module_or_path: new URL("WASM", import.meta.url) }).catch((error) => {
  document.getElementById("loading").textContent = "The page could not start: " + error;
});
