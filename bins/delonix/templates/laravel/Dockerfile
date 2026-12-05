# The DEVELOPMENT image: FrankenPHP with Composer, the dev dependencies and a
# shell. NOT the one you ship — `Dockerfile.prod` builds the image that
# `compose.yaml` runs and that `.github/workflows/publish.yml` signs and
# pushes, and that is the only one which should ever reach a registry.
#
#   docker build -t __NAME__:devbox -f Dockerfile .
#   docker compose -f compose.yaml -f compose.dev.yaml up -d --build
#   delonix compose -f compose.yaml -f compose.dev.yaml up
#
# What it has that the production image deliberately has not: Composer, the
# dev dependencies (PHPUnit, Pint, PHPStan), php.ini-development — and no
# config cache, so a change in .env is read on the next request:
#
#   docker compose exec __NAME__ php artisan test
#   docker compose exec __NAME__ ./vendor/bin/pint
#
# PHP needs no watcher: the source is bind-mounted and opcache revalidates it,
# so an edit is live on the next request. The exception is `.env` and
# `config/`, which Laravel reads once per process — restart the container for
# those: `docker compose restart __NAME__`.
#
# The SOURCE is not copied in: compose.dev.yaml bind-mounts it, so the code the
# container runs is the code on your disk — and so is `vendor/`, which is why
# this image installs none. The entrypoint runs `composer install` on first
# start if the checkout has none, into the bind mount, so a machine with no PHP
# at all can still run this stack.
FROM dunglas/frankenphp:1-php8.4
# The same extensions as the production image (pcntl for the worker's SIGTERM,
# redis for the cache store, sockets for the RabbitMQ connection), plus the
# DEVELOPMENT php.ini: opcache revalidates timestamps, errors are displayed,
# assertions are on. Composer comes from its own official image rather than
# from an installer piped out of the network.
# The same `setcap -r` as Dockerfile.prod, where the reason is written out: a
# binary carrying file capabilities cannot be executed under `no_new_privs`,
# and frankenphp ships with `cap_net_bind_service=ep`. Nothing in this file
# needs it (the Caddyfile listens on a high port), and leaving it in place
# would only wait for the first hardened runtime.
RUN install-php-extensions pcntl redis sockets \
    && setcap -r /usr/local/bin/frankenphp \
 && cp "$PHP_INI_DIR/php.ini-development" "$PHP_INI_DIR/php.ini" \
 && groupadd -g 1000 dev \
 && useradd -u 1000 -g 1000 -m -s /bin/bash dev \
 && mkdir -p /var/lib/app && chown 1000:1000 /var/lib/app
COPY --from=composer:2 /usr/bin/composer /usr/bin/composer
# uid 1000 and not the production 10001: the container writes `vendor/`,
# `composer.lock` and the SQLite file into the bind-mounted checkout, and those
# should come out owned by you. COMPOSER_HOME and the caches go to /tmp, which
# compose.yaml mounts as a tmpfs — the root filesystem is read-only there and
# an overlay cannot turn that off.
ENV APP_ENV=development \
    APP_DEBUG=true \
    LOG_LEVEL=debug \
    LOG_CHANNEL=json \
    PORT=__PORT__ \
    APP_VERSION=dev \
    COMPOSER_HOME=/tmp/composer \
    COMPOSER_CACHE_DIR=/tmp/composer/cache \
    XDG_CONFIG_HOME=/tmp \
    XDG_DATA_HOME=/tmp
# No APP_CONFIG_CACHE/APP_ROUTES_CACHE/APP_EVENTS_CACHE here, deliberately:
# the production entrypoint caches the configuration at start, which in
# development would freeze .env at the moment the container booted.
WORKDIR /app
# Plain COPY and an explicit chmod, not `COPY --chmod=`: that flag needs
# BuildKit, and this image must also build under a plain `delonix build`.
COPY docker/entrypoint.dev.sh /usr/local/bin/entrypoint-dev.sh
RUN chmod 0755 /usr/local/bin/entrypoint-dev.sh
USER 1000:1000
EXPOSE __PORT__
# The same probe as the production image: `php -r`, because PHP is the one
# interpreter both images are guaranteed to have (the FrankenPHP base ships
# no curl). The start period covers a first `composer install`.
HEALTHCHECK --interval=10s --timeout=5s --start-period=240s --retries=5 \
    CMD php -r "exit(@file_get_contents('http://127.0.0.1:__PORT__/api/v1/health/live') === false ? 1 : 0);"
STOPSIGNAL SIGTERM
# Not `docker/entrypoint.sh`: that one caches the configuration, which is the
# right thing in production and wrong here. `docker/entrypoint.dev.sh` does the
# development version of the same steps and takes the SAME two modes (`serve`,
# `worker`), so compose.yaml's `command: ["worker"]` works unchanged for the
# queue container.
#
# Copied INTO the image rather than run from /app: the bind mount is what
# brings the source in, and a bootstrap script that only exists once the mount
# is there cannot be the thing that starts.
ENTRYPOINT ["/usr/local/bin/entrypoint-dev.sh"]
CMD ["serve"]
