# minobserve-server on Cloudflare

A Worker takes all requests, and starts the server in one [container](https://developers.cloudflare.com/containers/)
when it is needed. The container has no lasting disk, so the server
[keeps its log and tables in R2](../../server#when-the-disk-does-not-last). Agents anywhere can send to
the address of the Worker, over HTTPS. They still need a disk of their own.

This needs the paid plan of Workers, docker, Node.js, and what [build.sh](../../build.sh) needs.

1. Build the server, from the main directory:

   ```sh
   FEATURES=s3 NO_IMAGES=1 ./build.sh
   ```

2. Create the bucket, in this directory:

   ```sh
   npm install
   npx wrangler login
   npx wrangler r2 bucket create minobserve
   ```

3. In the dashboard, create an R2 API token that can read and write the objects of this bucket. Put
   your account ID into `AWS_ENDPOINT_URL` in [wrangler.jsonc](wrangler.jsonc).
4. Write a file `.dev.vars`, which git ignores:

   ```sh
   MINOBSERVE_USER="admin"
   MINOBSERVE_PASSWORD="..."
   AWS_ACCESS_KEY_ID="..."
   AWS_SECRET_ACCESS_KEY="..."
   MINOBSERVE_CLUSTERS="berlin-3:a-long-random-password
   paris-1:another-random-password"
   ```

   `MINOBSERVE_CLUSTERS` is the list of [logins for agents](../../server#clusters), which can only write. A secret has
   at most 5 KB.
5. Deploy. This also works for updates, and for changed settings and secrets:

   ```sh
   npx wrangler deploy --secrets-file .dev.vars
   ```

   Variables of your shell with the same names, such as `AWS_ACCESS_KEY_ID`, win over the file, so unset
   them first. A `$` in a password has to be written as `\$`. To delete a secret, use
   `npx wrangler secret delete`.

The agents then get `MINOBSERVE_URL=https://minobserve.YOUR-SUBDOMAIN.workers.dev`, and a name and password
of `MINOBSERVE_CLUSTERS` as `MINOBSERVE_USER` and `MINOBSERVE_PASSWORD`. The UI is at the same address.

## Good to know

- The server gets all variables and secrets that start with `MINOBSERVE_` or `AWS_`, so all its
  [settings](../../server#settings) work. `INSTANCE` is the size of the container. `lite` has 256 MB of
  memory, which is enough for the default settings.
- A changed deployment replaces the running container with the next request. Agents send again
  what gets no reply meanwhile.
- Without requests, the container stops after 15 to 30 minutes, and starts again with the next one.
  Agents that send all the time keep it running.
- Requests to the API without an `Authorization` or `Cookie` header do not start the container. All
  others do, also with a wrong login, since only the server can check it.
- Do not deploy a second Worker with the same `MINOBSERVE_S3_URI`. The two servers would stop each other
  all the time.
- The bucket must have no lifecycle rule that deletes objects.
- Containers that a Durable Object manages like this are in public beta.

[tests/cloudflare.py](../../tests/cloudflare.py) runs all this on one machine, with MinIO in place of R2.
