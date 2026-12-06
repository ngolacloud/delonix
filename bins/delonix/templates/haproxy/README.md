# __NAME__ (HAProxy __TEMPLATE_VERSION__)

An HAProxy L7 reverse proxy / load balancer scaffolded by
`delonix init -t haproxy -v __TEMPLATE_VERSION__`. It serves HTTPS on `__TLS_PORT__` (port `__PORT__` redirects there)
and, until you point it at real servers, answers requests itself so it runs
out of the box. Infrastructure only — there is no application code here.

What is already configured, and where (`haproxy.cfg`):

| Concern | What this template does |
|---|---|
| Health | `GET /healthz` → `200 ok` on both ports, answered by the proxy, kept out of the log |
| TLS | HTTPS with HTTP/2 on `__TLS_PORT__`; `__PORT__` redirects; one PEM mounted from `./tls` |
| Capacity | `maxconn 20000`, 2 threads, `nofile` 65 535, keep-alive and connection reuse to the backends |
| Privilege | starts as root to read the key, handles traffic as `haproxy` |
| Access log | one JSON object per request on stdout, with `request_id`, backend, server and termination state |
| Correlation | keeps the caller's `X-Request-ID` or mints one; forwards it to the backend and returns it |
| Security headers | `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`; `Server` removed — on proxied AND proxy-generated responses |
| Timeouts | connect 5 s, client/server 30 s, request headers 10 s, keep-alive 5 s, queue 30 s |
| Metrics | Prometheus exporter on `:8405/metrics`, not published by `compose.yaml` |
| Config check | `haproxy -c` runs at build time; a typo fails the build |

## Quickstart

```bash
delonix compose up                  # builds the image (runs `haproxy -c`) and starts it:
                                    # restart: always, 512M, 2 CPUs
sh scripts/smoke.sh                 # health, HTTPS, redirect, headers, request id
```

Expected: `smoke: all checks passed`. Or, in one command from an empty
directory: `delonix init -t haproxy --up __NAME__`, which ends by
printing the address to open.

On Docker or Podman, the same `compose.yaml`: `docker compose up -d --build`.

## Commands

| Task | Command |
|---|---|
| Build (with the config check) and run | `delonix compose up` |
| Status | `delonix compose ps` |
| Smoke test | `sh scripts/smoke.sh [https://127.0.0.1:__TLS_PORT__] [http://127.0.0.1:__PORT__]` |
| New or renewed certificate | `sh scripts/tls.sh` (see TLS below) |
| Reload config and certificate, no dropped connection | `delonix container kill -s USR2 __NAME__` |
| Validate the running config | `delonix container exec __NAME__ haproxy -c -f /usr/local/etc/haproxy/haproxy.cfg` |
| Logs | `delonix container logs -f __NAME__` |
| Metrics | `delonix container exec __NAME__ wget -qO- http://127.0.0.1:8405/metrics` |
| Stop and remove | `delonix compose down` |

A config edit has to reach the image: `haproxy.cfg` is baked into it, so
the normal path is edit → `delonix compose down && delonix compose up`
(`delonix compose up` alone rebuilds the image but keeps the running
container; `docker compose up -d --build` and `delonix init --up` recreate
it on their own). The live `USR2` reload and validate rows above are for quick tries.

## Layout

| Path | Purpose |
|---|---|
| `haproxy.cfg` | the whole configuration |
| `Dockerfile` | image build: config, `haproxy -c`, healthcheck |
| `compose.yaml` | how it runs: ports, the `./tls` mount, restart policy, memory, CPU, descriptors |
| `tls/` | certificate, key and `tls.pem` (both) — generated, never committed, never in the image |
| `scripts/tls.sh` | local certificate, install one, or Let's Encrypt (DNS-01) |
| `scripts/smoke.sh` | the checks above, against a running container |

## Load-balance real servers

In `backend app`: uncomment `option httpchk` and the `server` lines, point them
at your app containers, and delete the standalone `http-request return`. The
servers have to be reachable from this container: put them on the same
Compose network — add them as services in `compose.yaml`, or join the app's
network with `networks:` — and use their service names in the `server`
lines. `X-Request-ID` and `X-Forwarded-For` reach them already.

## TLS

HTTPS is on from the first start: `__TLS_PORT__` serves the site (HTTP/2, TLS
1.2 and 1.3, forward-secret suites only) and `__PORT__` redirects to it. HAProxy reads `tls/tls.pem`,
the certificate and the key in one file.

The certificate and key live in `./tls` on the host and are mounted read-only.
They are in `.gitignore` and `.dockerignore`: the key never reaches git or the
image.

| You want | Run |
|---|---|
| A local certificate (what `delonix init` already made) | `sh scripts/tls.sh` |
| More names on it | `sh scripts/tls.sh localhost 127.0.0.1 shop.test` |
| Browsers on this machine to trust it | install [mkcert](https://github.com/FiloSottile/mkcert), `mkcert -install` once, then `sh scripts/tls.sh` |
| To use a certificate you already have | `sh scripts/tls.sh install fullchain.pem privkey.pem` |
| A publicly trusted certificate | `sh scripts/tls.sh letsencrypt-dns example.org you@example.org` |

`tls.sh` reloads the running server; no restart, no dropped connection.

With mkcert the certificate is signed by a CA that exists only on this
machine; without it the certificate is self-signed, HTTPS works and browsers
warn. Neither is for the public internet.

### Let's Encrypt

HAProxy does not serve files, so the HTTP-01 webroot challenge is not wired
in this template; the certificate comes by DNS-01:
`sh scripts/tls.sh letsencrypt-dns <domain> <email>`. The script prints one
TXT record (`_acme-challenge.<domain>`), you create it at your DNS provider,
and it carries on by itself once the zone's own name servers answer with it.
Nothing has to reach this host, so it works behind NAT or CGNAT, and
`<domain>` may be a wildcard. The certificate is installed into `./tls` and
loaded with the same process id. Everything certbot keeps goes to
`./letsencrypt`, so no root is involved.

A certificate issued this way is renewed by running the command again (the CA
asks for a new record each time); set `DNS_AUTH_HOOK=<command>` (and
`DNS_CLEANUP_HOOK`) to have a script create the record through your
provider's API, and the script then prints the `certbot renew` line to put in
cron. Try it first with `LETSENCRYPT_STAGING=1`; `<email>` may be `-`, and
`ACME_SERVER=<directory-url>` points the script at another ACME CA. It needs
certbot and one of `dig`, `host` or `nslookup`.

`Strict-Transport-Security` is off on purpose: it pins the host name, every
port of it, and on `localhost` that would force every other local service to
HTTPS. Turn it on in `haproxy.cfg` once this serves a real domain.

To generate the project on other ports or with your own name on the certificate:
`delonix init -t haproxy --port 9080 --tls-port 9443 --hostname shop.test`.

To serve on the standard ports, publish `"80:__PORT__"` and `"443:__TLS_PORT__"` in
`compose.yaml` (a rootless host needs `install.sh --low-ports`
first) and drop `:__TLS_PORT__` from the redirect in `haproxy.cfg`. The published
ports bind `127.0.0.1` as written; drop that prefix to accept other machines.

## Sized for load

| Setting | Value | Why |
|---|---|---|
| `maxconn` (global) | 20 000 | concurrent connections for the whole process |
| `nbthread` | 2 | one per CPU the container is allowed; the default counts the host's cores |
| `ulimit nofile` | 65 535 | a proxied connection is two descriptors |
| `http-reuse safe` + keep-alive | on | idle backend connections are shared instead of reopened |
| `retries 2` + `option redispatch` | on | a request is retried on another server when one stops answering |
| `tune.ssl.cachesize` | 40 000 | resumable TLS sessions |

`compose.yaml` gives it 2 CPUs, 512 MiB and 65 535 file descriptors. Raise the
numbers together: more CPUs without more workers is idle capacity, more
connections without more descriptors is `Too many open files`.

## Tests and CI

```bash
sh scripts/ci-check.sh        # builds the image, runs it, runs the smoke against it
sh scripts/smoke.sh           # just the smoke, against something already up
```

`scripts/ci-check.sh` is what `.github/workflows/ci.yml` and `.gitlab-ci.yml`
both run, so a green CI and a green local run mean the same thing. It needs
`docker`, `curl` and `openssl`, and it probes the server from OUTSIDE the
container on purpose — the status endpoint is restricted to the local machine,
so a probe from inside answers 200 and the check written as "this must NOT be
public" would fail against a configuration that is exactly right.

`sonar-project.properties` is ready for a `sonar-scanner` run; `CONTRIBUTING.md`
has the branching model, Conventional Commits and SemVer.

## Architecture: where to take this

**A rule before the menu: a configuration no test exercises is a guess.** This
project ships the test — `scripts/smoke.sh`, run in CI by `scripts/ci-check.sh` against the real image — and it is the thing to extend when you take one
of the paths below. An edge config is deployed far more often than it is read;
the smoke is what stands between a typo and a silent outage.

### What this project is today

A layer-7 load balancer and edge: TLS termination, HTTP→HTTPS, security
headers (`http-after-response`, so the proxy's OWN answers carry them too),
request-id correlation and a Prometheus endpoint. It balances; it does not
decide what an answer means.

### Path 1 — balance one application across instances

Replace the standalone backend with `server` lines and a health check. This is
what HAProxy is for, and it is a config change, not an architecture change.
*Patterns:* Health-checked pool, connection draining on reload (`SIGUSR2`
reloads config and certificate without dropping connections).

### Path 2 — API gateway with routing rules

`use_backend` on path or host ACLs, one backend per service. *Patterns:* API
Gateway, Bulkhead, Circuit breaker (`observe layer7` with `on-error`).

### Path 3 — blue/green and canary

Two backends and a weighted or ACL-driven split, flipped by a config reload.
*Patterns:* Canary release, feature-flag at the edge. **Decide where the
rollback switch lives before you need it** — a canary with no fast way back is
a slow outage.
### Choosing

| If your problem is… | Put it… | The sign you chose wrong |
|---|---|---|
| TLS, HTTP/2, compression, redirects | here, at the edge | the application has TLS code in it |
| who may call what, per user | in the application | the proxy config encodes business rules |
| rate limiting a whole site | here | each service re-implements it, differently |
| rate limiting one tenant's quota | in the application | the proxy needs to know about accounts |
| routing to several services | here (gateway) | the browser knows every service's address |
| shaping a response for one screen | in a BFF service behind this | the proxy rewrites JSON |

### What not to do yet

- **Do not put business rules in the proxy config.** It is not tested like code
  and it is deployed on another cadence; the day the rule is wrong, nobody
  looks here.
- **Do not terminate TLS twice.** Terminate once, here, and speak plain HTTP
  (or a separately-trusted mTLS) to the backends.
- **Do not grow one shared config for every service.** One file, many teams, is
  the merge conflict that becomes an outage.
- **Do not skip the smoke after a config change.** `scripts/smoke.sh` is the
  only thing standing between a typo and a silent 500.

## Troubleshooting

- **The build fails at `haproxy -c`** — the message names the line.
- **`503 Service Unavailable`** — every `server` in `backend app` is failing
  its health check, or none is declared and the standalone `return` was removed.
- **A host port below 1024** — publishing one needs the host to allow it
  (`net.ipv4.ip_unprivileged_port_start`); `delonix compose up` says so and
  names the fix. Keep `__PORT__`, or publish a high host port onto it.
- **`ps` shows a root process** — the master, which reads the private key and
  reloads the workers. The worker that handles traffic runs as `haproxy`
  (`user haproxy` in `haproxy.cfg`); `scripts/smoke.sh` checks it.
- **`unable to load certificate from file '…/tls.pem'`** at start — `./tls` is
  empty: run `sh scripts/tls.sh`.
- **The browser warns about the certificate** — expected with a self-signed
  one; see the TLS table for the two ways out.

## Choosing an HAProxy version

The default is `__TEMPLATE_VERSION__`, the line the official image tags as
`lts` when this template was last updated. Regenerate with `-v` to pin another
`haproxy:<version>-alpine` tag, e.g. `delonix init -t haproxy -v 3.2 --force .`
(`--force`: `init` never overwrites without it). `http-after-response` needs
HAProxy 2.2 or newer.

Reference: <https://docs.haproxy.org/>.

## Publishing

Two different things are called "publishing". This project does both.

### The image → a registry

`.github/workflows/publish.yml` runs on a `v*` tag (and on demand) and pushes to
GitHub Container Registry. **No secret is stored**: the registry login uses the
workflow's own `GITHUB_TOKEN`, and the signature is keyless — `id-token: write`
gets a short-lived OIDC token, and cosign turns it into a certificate recording
which workflow and which commit built the image. The push also carries an SBOM
and SLSA provenance.

Anyone can check an image before running it:

```bash
cosign verify \
  --certificate-identity-regexp '^https://github.com/<owner>/<repo>/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/<owner>/__NAME__@sha256:<digest>
```

For a manual push (unsigned):

```bash
docker login ghcr.io                                   # podman and Delonix take the same verbs
docker build -t ghcr.io/<owner>/__NAME__:dev .
docker push ghcr.io/<owner>/__NAME__:dev
```

### The service → the public internet

To show a running instance to someone without deploying it, Delonix opens a
tunnel — no account, no public IP, no port forwarding on your router:

```bash
delonix net tunnel expose __PORT__        # pinggy (default), prints the public URL
delonix net tunnel expose __PORT__ --provider cloudflare
delonix net tunnel expose __PORT__ --provider ngrok --token-secret ngrok-token
delonix get gateway                       # what is published right now
delonix delete gateway tunnel-__PORT__    # stop publishing
```

The tunnel forwards the **public** host name in the `Host:` header. A framework
that validates it has to be told the name, or it refuses every request while the
health probe — which answers before host validation — still reports the service
alive. `delonix net tunnel expose` prints the name and the setting to change.
