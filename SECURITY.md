# Security

Please report a vulnerability in private: on GitHub, choose **Security**, then
[**Report a vulnerability**](https://github.com/minobserve/minobserve/security/advisories/new). Do not
open a public issue for it. Say which version or commit you use, and how to repeat what you have seen.

You get a reply within 7 days, and after that news at least every 14 days until there is a fix. Please
keep it private until then, or for 90 days at most. We name you in the advisory if you like.

Only the latest release and `main` get fixes. Each fix is announced as a
[security advisory](https://github.com/minobserve/minobserve/security/advisories), with the versions that
have the problem, and is in the [changelog](CHANGELOG.md) and the notes of the release. To get a message,
choose **Watch**, **Custom**, **Security alerts** and **Releases** on GitHub.

## What the programs protect against

- Whoever has the login of an agent can write as its cluster, but not read, not write as another
  cluster, and not stop the server.
- What is in a log line can neither stop the agent nor the server, nor run in the UI.

## What you have to do

- The server has no TLS. Clusters elsewhere need a proxy with HTTPS in front of it, see
  [deploy/gateway](deploy/gateway).
- Agents need a [login of their own](server/README.md#clusters), never the main login.
- Whoever has the main login, or can read the data directory, can read all logs.
