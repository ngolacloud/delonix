"""The browser-facing side: the root page, and the admin's static files.

The regression this guards: `django.contrib.admin` was installed and routed
while `django.contrib.staticfiles`, STATIC_URL and STATIC_ROOT were not
configured at all. The login page answered 200 and rendered
`<link href="admin/css/base.css">` — a RELATIVE URL, resolved under /admin/ —
so it came up without a single line of CSS, in development and in the image
alike, while docker/launch.py was creating its superuser and printing the URL.
"""

from __future__ import annotations

import pytest
from django.conf import settings
from django.urls import reverse

from config.env import ConfigError, load


def test_root_serves_a_page_not_a_json_404(client):
    """`/` is the first URL anyone opens; it used to answer 404 not_found."""
    r = client.get("/")
    assert r.status_code == 200
    assert r["Content-Type"].startswith("text/html")
    body = r.content.decode()
    assert settings.APP.service_name in body
    assert "/admin/" in body, "the page points at the admin it tells you to use"


def test_the_admin_login_page_asks_for_its_css_by_absolute_url(client):
    r = client.get(reverse("admin:login"))
    assert r.status_code == 200
    body = r.content.decode()
    assert 'href="/static/admin/css/base.css"' in body, (
        "the admin's CSS must be an absolute /static/ URL; a relative one "
        "resolves under /admin/ and the page renders unstyled"
    )


def test_staticfiles_is_configured():
    assert "django.contrib.staticfiles" in settings.INSTALLED_APPS
    assert settings.STATIC_URL == "/static/"
    assert settings.STATIC_ROOT, "collectstatic needs somewhere to write"
    assert any("whitenoise" in m for m in settings.MIDDLEWARE), (
        "the distroless runtime has no web server in front of it"
    )


def test_debug_is_off_by_default_and_refused_in_production(tmp_path):
    """`make dev-web` turns it on; production will not load with it."""
    assert settings.DEBUG is False, "the running test settings"
    assert load({}, base_dir=tmp_path).debug is False
    assert load({"DEBUG": "true"}, base_dir=tmp_path).debug is True
    with pytest.raises(ConfigError) as info:
        load(
            {
                "APP_ENV": "production",
                "DEBUG": "true",
                "SECRET_KEY": "k" * 30 + "0123456789abcdefghij",
                "ALLOWED_HOSTS": "api.example.com",
                "DATABASE_URL": "sqlite:////data/db.sqlite3",
            }
        )
    assert any("DEBUG" in e for e in info.value.errors)
