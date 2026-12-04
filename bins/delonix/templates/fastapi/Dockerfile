# The DEVELOPMENT image. The production one is `Dockerfile.prod` (distroless),
# which is what `make publish`, `.github/workflows/publish.yml` and the Helm
# chart under `deploy/helm/` build and ship.
#
#   delonix compose up -f compose.yaml -f compose.dev.yaml      # or docker compose
#   docker build -t __NAME__:devbox .                           # standalone
#
# What it buys over the production image: a shell, the dev dependency group
# (pytest, ruff, mypy) and uvicorn's reloader. `compose.dev.yaml` bind-mounts
# this directory over /app, so an edit on the host restarts the server in place.
#
# Same Python as the production image (3.11) ON PURPOSE: a dev run that passes
# on a different interpreter than the one that ships is not a rehearsal.
FROM python:3.11.2-slim
# The virtualenv lives OUTSIDE /app, which `compose.dev.yaml` bind-mounts over
# — a venv built inside it would be hidden, and the host's own `.venv` belongs
# to the host interpreter.
ENV UV_COMPILE_BYTECODE=0 \
    UV_LINK_MODE=copy \
    UV_PYTHON_DOWNLOADS=never \
    UV_PROJECT_ENVIRONMENT=/opt/venv \
    PATH=/opt/venv/bin:$PATH \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1
RUN pip install --no-cache-dir --disable-pip-version-check uv==0.12.21
# uid 1000 is the first human user on a Linux desktop and in GitHub Actions, so
# a file the container writes into the bind-mounted checkout comes out owned by
# you and not by root. If `id -u` differs on your box, add `user: "<uid>:<gid>"`
# to the service in compose.dev.yaml.
RUN groupadd -g 1000 dev && useradd -u 1000 -g 1000 -m -s /bin/bash dev \
 && mkdir -p /opt/venv && chown -R 1000:1000 /opt/venv
WORKDIR /app
COPY --chown=1000:1000 . /app
USER 1000:1000
# WITH the dev group (the production image passes `--no-dev`) and EDITABLE (it
# passes `--no-editable`): the editable install points at /app, which is where
# the bind mount puts your source, so the reloader sees your edits.
RUN --mount=type=cache,target=/home/dev/.cache/uv,uid=1000,gid=1000 \
    if [ -f uv.lock ]; then uv sync --locked; else uv sync; fi
EXPOSE __PORT__
HEALTHCHECK --interval=10s --timeout=5s --start-period=20s --retries=5 \
    CMD ["/opt/venv/bin/python", "-c", "import urllib.request as u; u.urlopen('http://127.0.0.1:__PORT__/api/v1/health/live', timeout=3)"]
STOPSIGNAL SIGTERM
# Plain HTTP and the reloader, for a standalone `docker run` of this image.
# `compose.dev.yaml` overrides the command to add --ssl-certfile/--ssl-keyfile,
# because compose.yaml publishes an HTTPS port and the certificate is already
# mounted there. In Kubernetes the Ingress terminates TLS and the chart leaves
# TLS_CERT_FILE unset, so the pod speaks plain HTTP like this.
CMD ["/opt/venv/bin/uvicorn", "__MODULE__.server:dev_app", "--factory", "--reload", \
     "--host", "0.0.0.0", "--port", "__PORT__"]
