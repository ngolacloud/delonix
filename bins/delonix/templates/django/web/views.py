"""The page `/` serves.

A generated project answered `404 {"error": …}` on its own root, which is the
first URL anyone opens. This is a real page with the project's own state on
it — not a placeholder — so that `make dev` followed by a browser shows
something true about the service.
"""

from __future__ import annotations

from django.conf import settings
from django.http import HttpRequest, HttpResponse
from django.shortcuts import render

from core import health


def home(request: HttpRequest) -> HttpResponse:
    """The project's front door: what is running, and where to go next."""
    return render(
        request,
        "web/home.html",
        {
            "service": settings.APP.service_name,
            "version": settings.APP.service_version,
            "environment": settings.APP.app_env,
            "debug": settings.DEBUG,
            "readiness": health.state.status,
            "cache": "Redis" if settings.APP.redis_url else "in-process (LocMem)",
            "messaging": "RabbitMQ" if settings.APP.rabbitmq_url else "off",
        },
    )
