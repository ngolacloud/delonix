"""The browser-facing routes. HTML, not the JSON API."""

from __future__ import annotations

from django.urls import path

from web import views

urlpatterns = [path("", views.home, name="home")]
