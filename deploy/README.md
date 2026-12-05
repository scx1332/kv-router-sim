# Deployment: https://token-router.arkiv-global.net

```
browser ──TLS──> nginx (80/443) ──> routerlab on 127.0.0.1:7910
                                     ├─ /          built dashboard
                                     └─ /api/...   REST + /api/ws WebSocket
```

- **Service**: `routerlab.service` (systemd, `DynamicUser`), running the copy
  installed under `/opt/routerlab/{bin,scenarios,dashboard}`. Development keeps
  using port 7900 from the repository, so the two never collide.
- **Traffic**: the service starts a scenario by itself and restarts it whenever
  it finishes or is stopped (`serve --autostart`, see the root README).
- **Access**: watching is public (GET and the WebSocket). Every POST (start,
  stop, speed, router and knobs, killing a worker, compare) asks for the
  basic-auth login in `/etc/nginx/routerlab.htpasswd`. User `admin`; the
  password is in `~/.config/routerlab/admin-password` on this host.

## Releasing a change

```
deploy/deploy.sh             # cargo build --release, npm run build, install, restart
deploy/deploy.sh --no-build  # install what is already built
journalctl -u routerlab -f   # logs
```

## One-time host setup (already done on 2026-12-05)

```
sudo install -m 644 deploy/nginx-token-router.conf /etc/nginx/sites-available/token-router
sudo ln -s /etc/nginx/sites-available/token-router /etc/nginx/sites-enabled/token-router
printf 'admin:%s\n' "$(openssl passwd -apr1 "$(cat ~/.config/routerlab/admin-password)")" \
  | sudo tee /etc/nginx/routerlab.htpasswd >/dev/null
sudo chown root:www-data /etc/nginx/routerlab.htpasswd && sudo chmod 640 /etc/nginx/routerlab.htpasswd
sudo nginx -t && sudo systemctl reload nginx
sudo certbot --nginx -d token-router.arkiv-global.net --redirect
```

`nginx-token-router.conf` here is the file as it was *before* certbot added the
TLS lines. The live file is `/etc/nginx/sites-available/token-router`; edit
that one in place, or re-run certbot after reinstalling the template.

## Changing who can do what

- New password: write it to `~/.config/routerlab/admin-password`, repeat the
  `printf ... htpasswd` line above, reload nginx.
- Open the controls to everyone: delete the `limit_except` block in the live
  nginx file. Think twice: `POST /api/compare` runs several full simulations
  and anyone could stop or reconfigure the run.
- Lock viewing too: move `auth_basic` / `auth_basic_user_file` up to the
  `server` level.
