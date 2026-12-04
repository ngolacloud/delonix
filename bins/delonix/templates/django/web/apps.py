"""The browser-facing side of the project.

Kept apart from the capabilities on purpose: `notes` and `webhooks` answer
JSON on `/api/v1/…` and are described by `api/openapi.yaml`, while anything
here renders HTML for a person. The contract test (tests/test_openapi.py)
skips this app's routes for that reason, and the dependency rules in
ARCHITECTURE.md keep it out of the capabilities' imports.
"""

from __future__ import annotations

from django.apps import AppConfig


class WebConfig(AppConfig):
    default_auto_field = "django.db.models.BigAutoField"
    name = "web"
