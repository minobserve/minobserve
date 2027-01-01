// Runs minobserve-server in one container, which starts with the first request. The container has
// no lasting disk, so the server keeps everything in R2.

import { DurableObject } from "cloudflare:workers";

const PORT = 5080;
const CLIENT_IP = "x-mo-client-ip";
// Longer than the 10 minutes after which the server has moved its log to the tables.
const IDLE_MS = 15 * 60 * 1000;
const START_MS = 60 * 1000;
const STOP_MS = 30 * 1000;

// The list of clusters is a file for the server, but only a secret here.
const COMMAND = `
if [ -n "$CLUSTERS" ]; then
	(umask 077 && printf '%s\\n' "$CLUSTERS" >/clusters) || exit 1
	export MINOBSERVE_CLUSTERS_FILE=/clusters
	unset CLUSTERS
fi
exec /minobserve-server`;

function settings(env) {
	const isForServer = ([name, value]) =>
		/^(MINOBSERVE|AWS)_/.test(name) && typeof value === "string";
	return {
		...Object.fromEntries(Object.entries(env).filter(isForServer)),
		...(env.CLUSTERS && { CLUSTERS: env.CLUSTERS }),
		MINOBSERVE_PORT: String(PORT),
		MINOBSERVE_S3_LOG: "1",
		MINOBSERVE_CLIENT_IP_HEADER: CLIENT_IP,
	};
}

async function digest(value) {
	const bytes = new TextEncoder().encode(JSON.stringify(value));
	const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
	return Array.from(hash.slice(0, 16), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function unavailable(message) {
	// agents send again whatever got no success
	return Response.json({ code: 503, message }, { status: 503, headers: { "Retry-After": "5" } });
}

export class Server extends DurableObject {
	#starting;
	#stopped;
	#isCurrent = false;

	constructor(ctx, env) {
		super(ctx, env);
		if (ctx.container.running) this.#watch();
	}

	async fetch(request) {
		const { container } = this.ctx;
		if (!this.#isCurrent || !container.running) {
			// requests that come together share one start
			this.#starting ??= this.#start().finally(() => (this.#starting = undefined));
			try {
				await this.#starting;
			} catch (error) {
				console.error("The server does not start:", error);
				return unavailable("The server does not start");
			}
		}
		const url = new URL(request.url);
		url.protocol = "http:";
		url.host = "server";
		const inner = new Request(url, request);
		inner.headers.set(CLIENT_IP, request.headers.get("CF-Connecting-IP") ?? "");
		try {
			return await container.getTcpPort(PORT).fetch(inner);
		} catch (error) {
			console.error("The server does not reply:", error);
			return unavailable("The server does not reply");
		}
	}

	async #start() {
		const { container } = this.ctx;
		const image = container.images.server;
		const env = settings(this.env);
		const instance = this.env.INSTANCE || "lite";
		const config = await digest([image, env, instance, COMMAND]);
		// a container outlives the deployment of another image or other settings
		if (container.running && (await container.inspect())?.labels?.config !== config) {
			await this.#stop();
		}
		if (!container.running) {
			container.start({
				image,
				instance,
				env,
				entrypoint: ["/bin/sh", "-c", COMMAND],
				// for R2
				enableInternet: true,
				labels: { config },
			});
			this.#watch();
		}
		await container.setInactivityTimeout(IDLE_MS);
		await this.#waitForServer();
		this.#isCurrent = true;
	}

	/** The server needs no time to stop, since R2 has all that it has confirmed. */
	async #stop() {
		const { container } = this.ctx;
		this.#watch();
		container.signal(15);
		await Promise.race([this.#stopped, scheduler.wait(STOP_MS)]);
		if (container.running) await container.destroy();
		await this.#stopped;
	}

	async #waitForServer() {
		const { container } = this.ctx;
		const end = Date.now() + START_MS;
		while (Date.now() < end) {
			if (!container.running) throw new Error("it has stopped, see its log");
			try {
				const signal = AbortSignal.timeout(2000);
				const reply = await container.getTcpPort(PORT).fetch("http://server/healthz", { signal });
				await reply.body?.cancel();
				if (reply.ok) return;
			} catch {
				// it does not listen yet
			}
			await scheduler.wait(200);
		}
		throw new Error("it takes too long");
	}

	#watch() {
		this.#stopped ??= this.ctx.container
			.monitor()
			.then(() => console.log("The container has stopped"))
			.catch((error) => console.error("The container has failed:", error))
			.finally(() => {
				this.#stopped = undefined;
				this.#isCurrent = false;
			});
	}
}

const PATHS = /^\/($|web($|\/)|api\/|auth\/login$|config\/logout$|(health|write)z$)/;

export default {
	async fetch(request, env) {
		const { pathname } = new URL(request.url);
		// what scanners try must not start the container, which costs money
		if (!PATHS.test(pathname)) {
			return Response.json({ code: 404, message: "Not found" }, { status: 404 });
		}
		const { headers } = request;
		if (pathname.startsWith("/api/") && !headers.has("Authorization") && !headers.has("Cookie")) {
			return Response.json({ code: 401, message: "Please log in" }, { status: 401 });
		}
		// always the same name, since only one server may have the address in R2
		return env.SERVER.getByName("server").fetch(request);
	},
};
