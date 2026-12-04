"""ASGI entry point — the async counterpart of config/wsgi.py.

The project serves through gunicorn/WSGI (gunicorn.conf.py), and this file
changes nothing about that. It exists so the door is open: Channels,
WebSockets, server-sent events and an async server (`uvicorn
config.asgi:application`) all need an ASGI callable, and adding one later
means remembering the telemetry and readiness wiring below, which is easy to
get wrong twice.

Telemetry is configured here for the same reason as in wsgi.py: before Django
builds its middleware chain, and after any fork, because the SDK's batch
exporters own threads.
"""

from __future__ import annotations

import os

os.environ.setdefault("DJANGO_SETTINGS_MODULE", "config.settings")

from django.conf import settings
from django.core.asgi import get_asgi_application

from core import health, telemetry

telemetry.configure(settings.APP)
application = get_asgi_application()
health.state.mark_ready()
