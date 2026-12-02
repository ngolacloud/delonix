# HAProxy __TEMPLATE_VERSION__: L7 reverse proxy / load balancer, HTTPS on.
# The image compose.yaml builds — `delonix compose up` and `docker compose up
# -d --build` alike; on its own: `docker build -t __NAME__:dev .`
FROM haproxy:__TEMPLATE_VERSION__-alpine
COPY haproxy.cfg /usr/local/etc/haproxy/haproxy.cfg
# Validate the config at build time — fail fast on a typo. The certificate is
# mounted at run time and never enters the image, so the check runs on a copy
# without the TLS `bind` line; everything else is checked as written.
RUN sed '/ ssl crt /d' /usr/local/etc/haproxy/haproxy.cfg > /tmp/check.cfg && \
    haproxy -c -f /tmp/check.cfg && rm /tmp/check.cfg
EXPOSE __PORT__ __TLS_PORT__
# The engine probes this to mark the container healthy; compose.yaml repeats it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD wget -qO- http://127.0.0.1:__PORT__/healthz || exit 1
# The image's entrypoint runs this in master-worker mode, so `SIGUSR2` reloads
# the configuration and the certificate without dropping connections.
CMD ["haproxy", "-f", "/usr/local/etc/haproxy/haproxy.cfg"]
