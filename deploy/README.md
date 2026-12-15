# Hosting the Farsight server

The server is one program. Docker Compose runs it next to Caddy, which gets and renews the HTTPS certificate. Operators and machines both connect to the same address.

You need:

- A Linux host with Docker and Docker Compose, and bash and git for the build.
- A DNS name that points at the host, for example `remote.example.com`.
- Ports 80 and 443 open from the internet. Caddy needs port 80 to get the certificate and to redirect to HTTPS.

Video from every session passes through the server. A 5 Mbit/s session uses about 5 Mbit/s in and 5 Mbit/s out.

## Install

From the repository root:

```
./x server        # builds dist/farsight-server
./x web           # builds the viewer's WebAssembly into web/pkg
cd deploy
cp .env.example .env
chmod 600 .env
```

Edit `.env`. Set `FARSIGHT_ORIGIN` and `FARSIGHT_HOST` to your name, and set `FARSIGHT_ADMIN_PASSWORD` to at least 12 characters. The server refuses to start with a shorter one. `FARSIGHT_ORIGIN` has the form `https://host`, in lowercase, with no path and no `:443`. Machines remember that exact text, so changing it later means installing the agent again.

Start it:

```
docker compose up -d --build
docker compose logs server
```

Open `https://remote.example.com/healthz`. It answers `ok`. Then open `https://remote.example.com/` and log in with the password from `.env`.

## Add machines

In the console, create an enrolment token. It shows the command to run on the machine, as an administrator:

```
farsight.exe install --server https://remote.example.com --token TOKEN
```

A token works once and lasts 15 minutes.

To let people download the agent from the server, build it with `./x agent`, then copy it into the data volume:

```
docker compose cp ../dist/farsight.exe server:/data/farsight.exe
```

It is then served at `/download/farsight.exe`. Ship `THIRD-PARTY-LICENSES.txt` and `THIRD-PARTY-LICENSES-rust-std.html` from `dist/` with it.

## Use an existing reverse proxy

Skip Caddy and publish the server on the loopback address. Create `deploy/compose.override.yml`:

```yaml
services:
  server:
    ports: ["127.0.0.1:8080:8080"]
```

Start only the server, with `docker compose up -d --build server`. `FARSIGHT_HOST` must still have a value in `.env`; only Caddy reads it.

Your proxy must:

- Forward HTTPS to `http://127.0.0.1:8080` and pass WebSocket upgrades on `/ws/`.
- Pass the `Host` and `Origin` headers unchanged. The server accepts only an `Origin` equal to `FARSIGHT_ORIGIN`.
- Put the client's address last in `X-Forwarded-For`. The server reads it only when the proxy connects from a loopback or private address, and uses it for the login rate limit and the audit log.
- Allow idle WebSockets for at least 60 seconds and messages of 4 MiB. The server pings every 20 seconds.

The login rate limit counts each IPv4 address and each IPv6 /48: after 5 wrong passwords in 10 minutes, that address must wait until the oldest is 10 minutes old. It slows guessing but does not replace a good password, because someone with very many addresses can get around it. Use a long random one.

If every client looks like one address to the server, they share one count, and anyone who keeps sending wrong passwords keeps everyone out, the operator included. This happens when a proxy does not add the client's address, when the server sees the proxy at a public address, or when operators and the sender are behind one NAT.

## Back up

All state is in the `data` volume: `machines.json` and `audit.jsonl`. `machines.json` is replaced atomically, so a copy taken while the server runs is consistent.

```
docker run --rm -v farsight_data:/data:ro -v "$PWD":/backup busybox \
  tar czf /backup/farsight-data.tgz -C /data .
```

To restore into an empty volume:

```
docker run --rm -v farsight_data:/data -v "$PWD":/backup busybox \
  sh -c 'tar xzf /backup/farsight-data.tgz -C /data && chown -R 65532:65532 /data'
```

The `caddy` volume holds the certificate. Losing it costs only a new certificate request.

`audit.jsonl` grows without limit. To rotate it, run `docker compose stop server`, move the file out of the volume, and start the server again.

## Update

```
git pull
./x server && ./x web
cd deploy && docker compose up -d --build
```

The base images are pinned by digest in `Dockerfile`. To take newer ones, replace the digests there. The data volumes stay. Operators log in again, because login sessions live in memory. Agents reconnect by themselves. Agents are not updated by the server.

## Change the password

Edit `.env`, then run `docker compose up -d`.

## What the containers do

- Both run as user 65532 with a read-only root file system, no Linux capabilities and `no-new-privileges`.
- Only Caddy publishes ports. The server is reachable only on the Compose network.
- The administrator password is in the container's environment, so anyone who can run `docker inspect` can read it.

## Try it on one computer

This runs only the server, on `http://localhost:8080`, without Caddy, and only this computer can reach it. Browsers allow the viewer on `localhost` without HTTPS. Use it on a Windows computer with Docker Desktop, so that the agent can run there too.

In `deploy`, create `compose.override.yml`:

```yaml
services:
  server:
    ports: ["127.0.0.1:8080:8080"]
```

and set these in `.env`:

```
FARSIGHT_ORIGIN=http://localhost:8080
FARSIGHT_HOST=localhost
FARSIGHT_ADMIN_PASSWORD=choose a password
```

Start it with `docker compose up -d --build server`. Open `http://localhost:8080/`, not `http://127.0.0.1:8080/`: the server accepts only the origin in `FARSIGHT_ORIGIN`. Enrol the agent on the same computer with `farsight.exe install --server http://localhost:8080 --token TOKEN`. The agent accepts `http://` only for this computer.

Do not use Caddy with the name `localhost` for this. Caddy then signs its certificate with its own local certificate authority, which Windows does not trust, so the agent cannot connect unless that authority is added to the machine's trusted roots.

Remove everything with `docker compose down -v` and delete `compose.override.yml`. The `-v` deletes the machines and the audit log.
