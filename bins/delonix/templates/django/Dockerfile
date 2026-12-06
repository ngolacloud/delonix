# The DEVELOPMENT image. The production one is `Dockerfile.prod` (distroless),
# which is what `make publish`, `.github/workflows/publish.yml` and the Helm
# chart under `deploy/helm/` build and ship.
#
#   delonix compose up -f compose.yaml -f compose.dev.yaml      # or docker compose
#   docker build -t __NAME__:devbox .                           # standalone
#
# What it buys over the production image: a shell, the dev dependency group
# (pytest, ruff, mypy), and Django's autoreloader. The source is bind-mounted
# from the host by `compose.dev.yaml`, so an edit on the host restarts the
# server in place — no rebuild, no `compose up` again.
#
# Same Python minor as the production image (3.11) ON PURPOSE: a dev run that
# passes on a different interpreter than the one that ships is not a rehearsal.
FROM python:3.11-slim
# The virtualenv lives OUTSIDE /app. `compose.dev.yaml` bind-mounts the host
# checkout over /app, which would otherwise hide a venv built inside it — and
# the host's own `.venv` (from `make dev`) is built for the host interpreter.
ENV UV_COMPILE_BYTECODE=0 \
    UV_LINK_MODE=copy \
    UV_PYTHON_DOWNLOADS=never \
    UV_PROJECT_ENVIRONMENT=/opt/venv \
    PATH=/opt/venv/bin:$PATH \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    APP_VERSION=dev
RUN pip install --no-cache-dir uv==0.12.8
# uid 1000 is the first human user on a Linux desktop and in GitHub Actions, so
# files the container writes into the bind-mounted checkout (migrations, a new
# app) come out owned by you and not by root. If `id -u` says something else on
# your box, add `user: "<uid>:<gid>"` to the service in compose.dev.yaml.
RUN groupadd -g 1000 dev && useradd -u 1000 -g 1000 -m -s /bin/bash dev \
 && mkdir -p /opt/venv /data && chown -R 1000:1000 /opt/venv /data
WORKDIR /app
# Only the resolution inputs, so the dependency layer survives a source edit.
# No README.md: .dockerignore excludes *.md, and `pyproject.toml` declares no
# `readme` field, so nothing needs it. `uv.lock*` and not `uv.lock`: a project
# whose lock has not been written yet still builds (uv resolves instead).
COPY --chown=1000:1000 pyproject.toml ./
COPY --chown=1000:1000 uv.lock* ./
USER 1000:1000
# WITH the dev group (UV_NO_DEV is what the production image sets) so `pytest`,
# `ruff` and `mypy` run inside the container. `--no-install-project` installs
# the dependencies alone: the project itself arrives on the bind mount.
RUN --mount=type=cache,target=/home/dev/.cache/uv,uid=1000,gid=1000 \
    if [ -f uv.lock ]; then uv sync --locked --no-install-project; else uv sync --no-install-project; fi
COPY --chown=1000:1000 . /app
EXPOSE __PORT__
HEALTHCHECK --interval=10s --timeout=5s --start-period=20s --retries=5 \
    CMD ["/opt/venv/bin/python", "-c", "import urllib.request as u; u.urlopen('http://127.0.0.1:__PORT__/api/v1/health/live', timeout=2)"]
STOPSIGNAL SIGTERM
# The same PID-1 launcher as production: it applies the migrations when
# MIGRATE_ON_START=true, then execs the command below. The autoreloader is
# Django's own — it restarts the child, not PID 1, so the mount stays live.
ENTRYPOINT ["/opt/venv/bin/python", "/app/docker/launch.py"]
CMD ["/opt/venv/bin/python", "manage.py", "runserver", "0.0.0.0:__PORT__"]
