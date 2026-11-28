# scour

scour is a local search tool. One daemon asks DuckDuckGo by default. You and your agents use that daemon.
A person can turn on Bing in a configuration file, and Google with `--browser` or the `scour:browser` image.

scour is for personal use. Do not run scour as a public instance.

## Install

You can install scour without Rust. Download a binary from a GitHub Release, or pull one of the two images from GHCR.

### Binaries

Each release has a static musl binary for x86_64 and one for aarch64. The assets are on the
[releases page](https://github.com/shantanugoel/scour/releases).

1. Set `version` to the release without the leading `v`.

   ```sh
   version=0.1.0-rc.1
   ```

2. Download the tarball for your machine and its SHA-256 file.

   ```sh
   # x86_64
   curl -LO "https://github.com/shantanugoel/scour/releases/download/v$version/scour-$version-x86_64-unknown-linux-musl.tar.gz"
   curl -LO "https://github.com/shantanugoel/scour/releases/download/v$version/scour-$version-x86_64-unknown-linux-musl.tar.gz.sha256"

   # aarch64
   curl -LO "https://github.com/shantanugoel/scour/releases/download/v$version/scour-$version-aarch64-unknown-linux-musl.tar.gz"
   curl -LO "https://github.com/shantanugoel/scour/releases/download/v$version/scour-$version-aarch64-unknown-linux-musl.tar.gz.sha256"
   ```

3. Check the SHA-256 and unpack the tarball. This example uses x86_64.

   ```sh
   sha256sum -c "scour-$version-x86_64-unknown-linux-musl.tar.gz.sha256"
   tar -xzf "scour-$version-x86_64-unknown-linux-musl.tar.gz"
   ```

4. Start the daemon and search, as in [Run](#run).

   ```sh
   ./scour serve
   ```

   Run a search in a second terminal.

   ```sh
   ./scour search "rust async runtime"
   ```

### Images

Both images are on GHCR. Use the release version, without the leading `v`.

The plain image runs the HTTP engines. Start it with the port published on host loopback.

```sh
docker run -d --name scour -p 127.0.0.1:7268:7268 ghcr.io/shantanugoel/scour:0.1.0-rc.1
```

The browser image adds Chromium and Xvfb, and it starts with `--browser`. Start it with both ports published
on host loopback.

```sh
docker run -d --name scour-browser -p 127.0.0.1:7268:7268 -p 127.0.0.1:7269:7269 ghcr.io/shantanugoel/scour:0.1.0-rc.1-browser
```

## Build

1. Install Rust 1.98 or later, `cmake`, a C/C++ toolchain and `libclang`.
2. Unset `LIBCLANG_PATH` if it points at another clang. An ESP clang makes the build look for a 32-bit header.
3. In this directory, run:

   ```sh
   cargo build --release --locked
   ```

The program is `target/release/scour`.

## Run

The daemon listens on `http://127.0.0.1:7268`. No flag changes this address.

1. Start the daemon.

   ```sh
   ./target/release/scour serve
   ```

2. Run a search in a second terminal.

   ```sh
   ./target/release/scour search "rust async runtime"
   ```

   To ask only some engines for one query, pass a comma list to `--engines`. Each item is an engine name, or a
   name with a method after `@`.

   ```sh
   ./target/release/scour search --engines duckduckgo "rust async runtime"
   ```

   An item can name only an engine that the config enables. The same list works in
   `GET /search?q=<text>&engines=duckduckgo` and in the MCP `engines` argument, which is a JSON array, as in
   `"engines": ["duckduckgo@http"]`.

3. Check engine status without sending a search.

   ```sh
   ./target/release/scour status
   ```

`scour search` prints the results that the engines return. With only DuckDuckGo enabled, its saved page gives 10 results.
Each result has a title, a URL and a snippet. In the JSON answer, a Google result also has an optional `domain` field:
the host from `<cite>`. The CLI and MCP text do not show it.
The URL of a Google web result is the Google redirect. The URL of a Google video card is the video address.

When several engines are enabled, the daemon queries them in parallel. A query with `--engines` asks only the
named engines. The daemon reports their states in config order. Each answer has `engines[]`, and each entry has
`name`, `method`, `state`, `daily_count` and `daily_limit`. `method` is `http` or `browser`.
The daemon takes one result from each engine in config order, then repeats for each rank.
It keeps the first occurrence of each exact URL and numbers the merged results from 1.

| State | Meaning |
| --- | --- |
| `ok` | The engine returned results. |
| `empty` | DuckDuckGo showed its no-results marker, or Bing returned HTTP 200 with no recognized results. |
| `blocked` | The engine is resting, returned HTTP 403 or 429, DuckDuckGo showed a challenge page, or Google showed its `/sorry/` page. |
| `limited` | The engine reached its daily limit, or its next pace slot is more than 30 seconds or one refill interval away. |
| `parse_failed` | DuckDuckGo returned HTTP 200 with neither recognized results nor a no-results marker. Google returned HTTP 200 without a challenge or results. |
| `error` | The request failed, timed out, or returned another non-200 status without a recognized challenge. |

The CLI prints results and `ok` or `empty` summaries to stdout. It prints `blocked`, `limited`, `parse_failed` and `error` to stderr.
If no engine returns `ok` or `empty`, stdout is empty and the CLI exits with code 1.
Each summary line starts with `name@method`, for example `duckduckgo@http: ok (8 results) (1/100 daily)`.

A bad `engines` list stops the query with HTTP 400 (MCP `isError: true`), and no engine request goes out.
The message names the item. A bad list has an unknown name, an engine that is not enabled, `google@http`, a duplicate name,
an empty list, or an unknown method. An `@browser` item requires `scour serve --browser`.

After a block, the daemon skips requests to that engine for 10 minutes by default. Each consecutive block doubles the rest, up to 4 hours.
An `ok` response resets the backoff. An `empty`, `parse_failed` or `error` response leaves it unchanged.
The blocking search and searches during the same rest window report the same `ready_at` in RFC 3339 UTC.
By default, each engine starts with three pace tokens and gains one every 120 seconds, up to three.
A search can wait up to 30 seconds or one refill interval, whichever is shorter.
It checks for rest again before it sends the request.
By default, each engine allows 100 requests in a rolling 24-hour window. Failed requests count toward this limit.
While the engine rests or the search is limited, the daemon skips the request and adds nothing to the count.
The daemon keeps these counts in memory and resets them on restart.

After a paced run of 60 queries, DuckDuckGo blocked the test IP for more than 12 hours.
The research estimate was 50 to 100 queries per day from one IP. [Spike #14](https://github.com/shantanugoel/scour/issues/14) and [follow-up #35](https://github.com/shantanugoel/scour/issues/35).

Both `blocked` and `limited` search responses give a `ready_at` time.
The CLI and MCP text show the timestamp and the remaining time rounded up to seconds.
If the rounded time is 60 seconds or more, they show it in minutes rounded up.

`GET /status` returns each engine's name, last state, daily count and daily limit.
Before the first search, the CLI shows `idle` and the JSON field `last_state` is `null`.
Status shows `ready_at` for active rest, a full daily window, or a pace wait longer than 30 seconds or one refill interval.
When a deadline appears, `scour status` also prints the remaining time.

### Run with Chrome

Install Chrome or Chromium and put `Xvfb` on `PATH`. Set `CHROME` to the executable path to choose a specific Chrome.
The default config does not enable Google. Add it to the config file that the daemon reads:

```toml
engines = ["duckduckgo", "google"]
```

Then start the daemon with the browser and run the queries:

```sh
./target/release/scour serve --browser
# In a second terminal:
./target/release/scour search --engines duckduckgo@browser "rust async runtime"
./target/release/scour search --engines google "rust async runtime"
```

Google only uses the browser. A bare `google` item is the browser method, and `google@http` is a bad item.
A Google web result URL is the absolute `/goto?url=` redirect, because the result page gives no free target URL.
A `/url?q=<target>` link uses the plain target, because it needs no extra request. A video card uses its exact
`data-curl` URL when that is an http(s) URL on another site. Each result has `domain` when `<cite>` shows a host.
The `/sorry/` page gives `blocked`, and changed result markup gives `parse_failed`.

Chrome runs up to four query tabs. Each browser query has 40 seconds for pacing, startup, the tab wait and the page.
The page gets up to 10 seconds within that budget.

Chrome starts on the first browser query. Its DevTools port is fixed at `127.0.0.1:7269`.
A user-supplied Chrome DevTools URL is planned. HTTP and browser queries share the engine's limits and rest.
The daemon keeps the temporary profile in `/dev/shm/scour-<uid>`, a memory-backed directory with mode `0700`.
Each Chrome session uses the short run directory `<root>/<pid>-<nanos>` for its profile and `TMPDIR`, because
Chrome's Unix socket path has a length limit. It uses the same directory for its `HOME` and XDG directories.
This keeps Chrome's crash dumps, NSS database and font cache in the directory that the daemon deletes. The
daemon deletes everything in the root at start.
The daemon stops Chrome and Xvfb after 90 minutes without a browser query or a successful challenge solve.
Set `[browser] idle_seconds` to change this time. An open challenge keeps Chrome running.
A `kill -9` of the daemon also stops Chrome and Xvfb. The next `scour serve --browser`
deletes the left-over profile before the first query. Stop the daemon with Ctrl-C or SIGTERM to close Chrome
and Xvfb and delete the temporary profile. The default 64 MiB of `/dev/shm` in Docker is enough; the profile
used 6.1 MiB after 60 pages.

### Open a Google challenge

If Google sends a reCAPTCHA page, the engine rests and scour keeps the tab open for a person.
`scour search` prints the live link to stderr, even when the search has no results.
`scour status` prints the link to stdout without sending an engine request.

`GET /search`, MCP `structuredContent`, and `GET /status` include a `challenges` array. It is empty when no
matching challenge is open. Search answers include challenges for the requested engines. Status includes all open challenges.
Each item has these fields.

| Field | Value |
| --- | --- |
| `id` | Chrome's DevTools target ID for the tab |
| `engine` | `google` |
| `kind` | `recaptcha` |
| `page_url` | The page URL with only the scheme, host, port and path |
| `live_url` | The Chrome DevTools inspector link on `127.0.0.1:7269` |
| `expires_at` | When scour closes the tab, equal to the engine's `ready_at` |

An open challenge uses one of the four query tabs. When the tab loads Google results, scour ends the rest,
removes the challenge, and closes the tab. The next search uses the same Chrome session if it is still running.
If you close the tab or the browser session ends first, the challenge leaves the list and the rest continues.

The link gives full control of the scour Chrome session. Give the link to the person who will use it.
For a daemon on another machine, run this command on the computer where you will open the link.

```sh
ssh -L 7269:127.0.0.1:7269 <host>
```

Open the `live_url` in Chrome on that computer. Keep the link unchanged, with `127.0.0.1` and port `7269`.
Chrome checks the inspector's Origin against its own loopback address and port.

## Docker

Two images share one `Dockerfile`. The plain image runs the HTTP engines. The browser image adds Debian Chromium
and Xvfb for Google and for `name@browser` queries.

### The scour image

1. Build the image from this directory.

   ```sh
   docker build -t scour .
   ```

2. Start the container with the port published on host loopback.

   ```sh
   docker run -d --name scour -p 127.0.0.1:7268:7268 scour
   ```

The plain image contains no Chrome and no Xvfb. It cannot use Google or an `@browser` item.
The image is about 147 MB on x86_64 and 167 MB on arm64.
Use `http://127.0.0.1:7268` on the host to reach the daemon.

On arm64, `docker build -t scour .` builds natively. On x86_64, enable arm64 emulation through `binfmt`
before using the following build command.

```sh
docker build --platform linux/arm64 -t scour:arm64 .
```

Copy the static aarch64 binary from `scour:arm64` into the current directory with `docker cp`.

```sh
container=$(docker create --platform linux/arm64 scour:arm64)
docker cp "$container:/usr/local/bin/scour" .
docker rm "$container"
```

### The scour:browser image

Build the `browser` target. It adds Chromium and Xvfb. The image is about 1.16 GB on x86_64 and 1.18 GB on arm64.

```sh
docker build --target browser -t scour:browser .
```

Add `--platform linux/arm64` for an arm64 image. On x86_64, enable emulation as shown above. The runtime
packages install under QEMU, so this build is slow. Under QEMU, the children of Chrome's zygote die at start,
so set `CHROME` to a wrapper that adds `--no-zygote` to try the image.

Start it with both ports published on host loopback.

```sh
docker run -d --name scour-browser \
  -p 127.0.0.1:7268:7268 -p 127.0.0.1:7269:7269 \
  scour:browser
```

The image starts `scour serve --browser`. Its config at `/home/scour/.config/scour/config.toml` enables
DuckDuckGo and Google. Google is on in this image only. The plain image and the binary keep DuckDuckGo only.

A live Google search used a peak of 514 MiB in the container on x86_64. The peak memory on the Raspberry Pi is
not measured yet. The profile used about 6 MiB of `/dev/shm` after a browser query, so the default 64 MiB is
enough. Chrome runs as user `scour` (UID 10001) with `--no-sandbox`. `docker stop` deletes the profile and ends
in under 2 s.

### Pass a config file

Arguments after the image name replace the default `--browser`, so include it when you pass a config file.
Mount the file read-only and pass its path inside the container.

```sh
docker run -d --name scour-browser \
  -p 127.0.0.1:7268:7268 -p 127.0.0.1:7269:7269 \
  -v "$PWD/config.toml:/etc/scour/config.toml:ro" \
  scour:browser --config /etc/scour/config.toml --browser
```

The plain image accepts the same `--config` option.

```sh
docker run -d --name scour -p 127.0.0.1:7268:7268 \
  -v "$PWD/config.toml:/etc/scour/config.toml:ro" scour --config /etc/scour/config.toml
```

### Use a host profile directory

The browser keeps its temporary profile in `/dev/shm/scour-10001` inside the container. To use a host
memory-backed directory, create it for UID 10001 and mount it at that path.

```sh
sudo install -d -o 10001 -g 10001 -m 700 /dev/shm/scour-demo
docker run -d --name scour-browser \
  -p 127.0.0.1:7268:7268 -p 127.0.0.1:7269:7269 \
  -v /dev/shm/scour-demo:/dev/shm/scour-10001 \
  scour:browser
```

The directory must belong to UID 10001. Otherwise the daemon exits with code 1. Use a dedicated directory: the daemon deletes every entry in the profile root at start.

### Risks

Never publish port 7269 without `127.0.0.1`. The DevTools port gives full control of the browser to anyone who
can reach it: they can read pages, cookies and sessions, and they can navigate. `-p 7269:7269` opens it to the
LAN. `-p 7268:7268` opens the daemon in the same way.

Other containers on the same Docker network can reach the daemon and the DevTools port even when the published
ports use host loopback. If you run other containers, create a separate network with
`docker network create scour`. Add `--network scour` before the image name and leave unrelated containers off that
network.

`--network host` is not supported. With host networking, the forwarder listens on the host's LAN address, so
ports 7268 and 7269 are open to the LAN.

## Use MCP

The daemon also answers MCP over streamable HTTP at `http://127.0.0.1:7268/mcp`. It has one tool, `search`, with
the required argument `query` and the optional `engines` list. `engines` takes the same items as `--engines`.
`structuredContent` is the `GET /search` JSON, and `content[0].text` is the text of
`scour search`. A blank query, a bad `engines` list, or an answer in which no engine returns `ok` or `empty` sets `isError`.

To add the server to Claude Code:

```sh
claude mcp add --transport http scour http://127.0.0.1:7268/mcp
```

The tool description tells the agent that titles and snippets are untrusted web text.
It tells the agent to give each challenge link to a person and never open it.

The daemon requires exactly one `Host` header with `127.0.0.1` or `localhost`, with any valid port.
A request can have at most one `Origin` header. If present, it must be `http://127.0.0.1[:port]` or
`http://localhost[:port]`. The daemon rejects requests that fail these checks with HTTP 403 and
`{"error":"the Host or Origin is not local"}`. This stops a web page from reaching the daemon through a
name that points at `127.0.0.1` (DNS rebinding).

## Configure

By default, scour asks DuckDuckGo only. To turn on Bing, write this file:

```toml
# $XDG_CONFIG_HOME/scour/config.toml, or $HOME/.config/scour/config.toml
engines = ["duckduckgo", "bing"]
```

Or start the daemon with a file:

```sh
./target/release/scour serve --config /path/to/config.toml
```

The `engines` list accepts `duckduckgo`, `bing` and `google`. A bare name uses the engine default: `http` for
DuckDuckGo and Bing, and `browser` for Google.
With `scour serve --browser`, use `engines = ["duckduckgo@browser", "google"]` to send DuckDuckGo through Chrome
and to add Google.
An item that needs the browser stops startup with exit code 1 if the browser tier is off.
`google@http` is a bad item, because Google has no `http` method.
Invalid TOML stops the daemon with exit code 1. The same exit code applies to an unknown key, an unknown or
duplicate engine name, an unknown method, an empty list, or a missing `--config` file.
A TOML error shows a redacted parser message and the line number.

Set the optional `proxy` key to send engine requests through one proxy.

```toml
proxy = "http://127.0.0.1:8080"
```

Use an `http://`, `socks5://`, or `socks5h://` URL with a host.
The URL has no path, query, or fragment. You can end it with a bare `/`.
The default ports are 80 for HTTP and 1080 for SOCKS5.
For authentication, put the username and password before the host in the URL, with special characters percent-encoded.
An unencoded `#`, `?`, or `/` in the password stops startup with exit code 1 and a message to percent-encode the password.
The daemon prints only the proxy scheme, host and port at startup.
An invalid proxy URL stops startup with exit code 1.
If the proxy fails, the engine reports `error` and the daemon makes no direct request.

With `--browser`, Chrome sends all its traffic through `proxy`, and never goes direct. The proxy resolves
engine hostnames for all three schemes. A proxy with a user name or a password stops `--browser` with exit
code 1. With no proxy, Chrome connects to engines over IPv4 only, through a local forwarder.
Chrome rejects `socks5h`, so scour passes that scheme to Chrome as `socks5`. Chrome's `socks5` sends the
engine hostname to the proxy.

For HTTP queries with `socks5://`, scour resolves engine hostnames locally and uses IPv4.
With `http://` and `socks5h://`, the proxy resolves engine hostnames and chooses IPv4 or IPv6.
The CLI connects to the local daemon directly, regardless of the config or environment proxy settings.

Use `[limits]` to configure the pace and daily limit for every enabled engine. Each engine keeps its own counts.
This example shows the defaults. Each omitted key keeps its default.

```toml
[limits]
burst = 3
refill_seconds = 120
daily = 100
```

Use whole numbers from 1 to 1000 for `burst`, 1 to 86400 for `refill_seconds`, and 1 to 4294967295 for `daily`.
For an invalid value, the daemon exits with code 1 and names the key without showing its value.
An unknown key or an engine subtable such as `[limits.google]` also stops startup with exit code 1.

Use `[browser] idle_seconds` to set the idle stop for Chrome. This example shows the default of 90 minutes.

```toml
[browser]
idle_seconds = 5400
```

Use a whole number of seconds from 1 to 86400. An invalid value exits with code 1 and names the key.
The key loads with or without `--browser`.

For local testing, set a positive base rest duration in seconds and point enabled engines at test servers.

```toml
[testing]
rest_seconds = 5

[testing.base_urls]
duckduckgo = "http://127.0.0.1:8080"
```

Each URL must use HTTP or HTTPS. A key for an unknown or disabled engine stops the daemon with exit code 1.
Each engine still uses its normal search path and query parameters.

To try the Google handoff locally, start the fixture server and set `google = "http://127.0.0.1:8080"` under
`[testing.base_urls]`. Start scour with `google` enabled and `--browser`. Open the live link and click **Solve (local test)**.

```sh
cargo run --example challenge_server -- 127.0.0.1:8080
```

To run the fixture in a second container, build the `challenge-server` image. Run both containers on the same Docker
network and use the fixture container's name and port `8080` in the Google base URL.

```sh
docker build --target challenge-server -t scour-challenge-server .
```

## Check

Install Chrome or Chromium, `openssl`, and either Xvfb or Docker. If `Xvfb` is absent from `PATH`, the first run
builds the `scour-check-xvfb` Docker image. If Docker is available, the check also tests that shim.
You can run the check while `scour serve --browser` has Chrome open.

```sh
scripts/check
```

The command checks the format and runs Clippy with warnings as errors.
It also runs the tests, which use saved pages, loopback servers, and headful Chrome.

## Size and memory

The release binary size, in bytes:

```sh
stat -c %s target/release/scour
```

The measured binary size is 17657880 bytes.

The idle daemon memory, in kilobytes (`VmRSS`):

```sh
./target/release/scour serve --config /dev/null >/dev/null & pid=$!; sleep 1; awk '/^VmRSS:/ { print $2 }' /proc/$pid/status; kill $pid
```

The median of five starts is 11248 kB.

## Licence

scour is under the Apache License 2.0. The text is in `LICENSE`.
