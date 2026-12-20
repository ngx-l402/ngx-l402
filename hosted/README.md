# ngx-l402-hosted

The service behind <https://ngx-l402.org/monetize/>. Owners of an MCP server or HTTP API sign up there, and it writes an
nginx location with `l402` for each of them. Payments go straight to the owner's Lightning address.

The page itself is `monetize/` in [ngx-l402/ngx-l402.org](https://github.com/ngx-l402/ngx-l402.org).

## Run it locally

Needs Docker, cargo and python3.

```bash
SITE_DIR=path/to/ngx-l402.org hosted/dev/up.sh
hosted/dev/down.sh    # --reset also clears the endpoints
```

## Set up a server

Point `gw.ngx-l402.org` and `api.ngx-l402.org` to the server and open ports 80 and 443. Then, as root on Debian or Ubuntu:

1. Install nginx from [nginx.org](https://nginx.org/en/linux_packages.html), in the exact version the module was
   [built for](../docs/install-manual.md). It loads into no other, so hold nginx at that version.

   ```bash
   apt-get install nginx=VERSION redis-server certbot openssl sqlite3 sudo
   apt-mark hold nginx
   systemctl start nginx redis-server
   ```

2. Make Redis keep its record of used payments across restarts.

   ```bash
   redis-cli config set appendonly yes
   redis-cli config set maxmemory-policy noeviction
   redis-cli config rewrite
   ```

3. Install the module and the service (`cargo build --release --locked` in `hosted/`).

   ```bash
   useradd --system --shell /usr/sbin/nologin l402hosted
   install -d -o l402hosted -g l402hosted -m 750 /var/lib/ngx-l402-hosted /etc/nginx/l402-hosted
   install -m 644 libngx_l402_lib.so /etc/nginx/modules/
   install -m 755 hosted/target/release/ngx-l402-hosted /usr/local/bin/
   echo 'l402hosted ALL=(root) NOPASSWD: /usr/sbin/nginx -t, /usr/sbin/nginx -s reload' > /etc/sudoers.d/ngx-l402-hosted
   chmod 440 /etc/sudoers.d/ngx-l402-hosted
   ```

4. Fill in the settings: `ROOT_KEY` in the first file, `ADMIN_TOKEN` and `BLOCKED_UPSTREAM_IPS` in the second.

   ```bash
   install -m 600 hosted/deploy/nginx-module.env.example /etc/nginx-l402.env
   install -m 600 hosted/deploy/env.example /etc/ngx-l402-hosted.env
   ```

5. Get the certificates while nginx still runs its default site: the gateway's `nginx.conf` doesn't load without them.

   ```bash
   mkdir -p /var/www
   ln -sfn /usr/share/nginx/html /var/www/certbot
   for name in gw api; do
     certbot certonly --webroot -w /var/www/certbot -d $name.ngx-l402.org --deploy-hook 'systemctl reload nginx'
   done
   ```

6. Switch to the gateway.

   ```bash
   install -m 644 hosted/deploy/nginx.conf /etc/nginx/nginx.conf
   install -Dm 644 hosted/deploy/nginx-l402.conf /etc/systemd/system/nginx.service.d/l402.conf
   install -m 644 hosted/deploy/ngx-l402-hosted.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable redis-server nginx ngx-l402-hosted
   systemctl restart nginx ngx-l402-hosted
   curl -f --retry 5 https://gw.ngx-l402.org/ https://api.ngx-l402.org/healthz
   ```

## Back it up

- `hosted.db` has every endpoint, and lost manage links can't be made again. It uses SQLite's WAL mode, so don't copy the
  file while the service runs:

  ```bash
  sqlite3 /var/lib/ngx-l402-hosted/hosted.db ".backup /path/to/hosted.db"
  ```

- `/etc/nginx-l402.env`: with another `ROOT_KEY`, payments that aren't used yet stop working.
- `/etc/ngx-l402-hosted.env`.

The endpoint files in `/etc/nginx/l402-hosted` are written from the database at every start. With an empty database next to
them, the service refuses to start.

## See and disable endpoints

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" https://api.ngx-l402.org/api/admin/apis
curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" https://api.ngx-l402.org/api/admin/apis/ID/disable    # or enable
```
