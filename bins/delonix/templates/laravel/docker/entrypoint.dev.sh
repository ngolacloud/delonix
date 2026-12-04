#!/bin/sh
# The DEVELOPMENT entrypoint, baked into the dev image at
# /usr/local/bin/entrypoint-dev.sh. `docker/entrypoint.sh` is the production
# one and stays as it is; the two differ in three deliberate ways:
#
#   - the dependencies are installed here if the bind-mounted checkout has no
#     vendor/, so the stack comes up on a machine with no PHP;
#   - the configuration is CHECKED but never CACHED: `config:cache` in
#     development freezes .env at the moment the container booted;
#   - the server runs with whatever php.ini-development says (opcache
#     revalidates timestamps), so an edit is live on the next request.
#
# Modes: `serve` (default) and `worker`, the same two names compose.yaml uses,
# so the overlay needs no command of its own.
set -eu
cd /app
mode="${1:-serve}"

if [ ! -d vendor ]; then
  echo "vendor/ is missing: composer install (first start only)" >&2
  composer install --no-interaction --no-progress
fi

# Refuses to start on a bad configuration, listing every problem at once.
# APP_KEY is not required outside production, but `delonix init` generated one
# in .env anyway.
php artisan app:check-config

case "$mode" in
  serve)
    db="${DB_DATABASE:-}"
    if [ "${DB_CONNECTION:-sqlite}" = sqlite ] && [ -n "$db" ] && [ ! -e "$db" ]; then
      mkdir -p "$(dirname "$db")"
      touch "$db"
    fi
    php artisan migrate --force --no-interaction
    # exec: FrankenPHP becomes PID 1's process image, so SIGTERM reaches
    # Caddy's shutdown_delay/grace_period exactly as in production.
    exec frankenphp run --config /app/Caddyfile
    ;;
  worker)
    # The web container migrates; wait (bounded) until it has.
    i=0
    until php artisan migrate:status --pending >/dev/null 2>&1; do
      i=$((i + 1))
      if [ "$i" -ge 60 ]; then echo "worker: schema not migrated after 60s" >&2; exit 1; fi
      sleep 1
    done
    exec php artisan queue:work --sleep=1 --max-time=3600 --no-interaction
    ;;
  *)
    exec "$@"
    ;;
esac
