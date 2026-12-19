"""One request that creates a note must leave ONE trace across the incoming
request, the use case, the outbound webhook call and the log lines — that is
what makes a failure findable from any of the three."""

from __future__ import annotations

import threading

import httpx
import pytest
from fastapi.testclient import TestClient

from __MODULE__.app import (
    create_app,
)
from __MODULE__.observability.telemetry import (
    _resource,
)
from __MODULE__.webhooks.signature import (
    verify,
)

from .conftest import KEY, SECRET, JsonLines, Spans, make_settings


def test_one_trace_across_request_use_case_outbound_call_and_logs(
    spans: Spans, logs: JsonLines
) -> None:
    received: list[httpx.Request] = []
    arrived = threading.Event()

    def receiver(request: httpx.Request) -> httpx.Response:
        received.append(request)
        arrived.set()
        return httpx.Response(204)

    app = create_app(
        make_settings(
            webhook_target_url="https://receiver.test/hook", webhook_target_secret=SECRET
        ),
        spans.telemetry,
        webhook_client=httpx.AsyncClient(transport=httpx.MockTransport(receiver)),
    )
    with TestClient(app) as client:
        assert client.post("/api/v1/notes", json={"title": "traced"}).status_code == 201
        assert arrived.wait(5), "the outbound webhook never arrived"
    # Leaving the block ran the lifespan shutdown: the queue is drained.

    by_name = {s.name: s for s in spans.finished()}
    server = by_name.get("POST /api/v1/notes")
    assert server is not None, sorted(by_name)
    trace_id = server.context.trace_id
    for name in ("notes.create", "webhook.deliver", "POST"):
        assert name in by_name, sorted(by_name)
        assert by_name[name].context.trace_id == trace_id, name

    request = received[0]
    # traceparent: 00-<trace id>-<span id>-<flags>
    assert request.headers["traceparent"].split("-")[1] == format(trace_id, "032x")
    verify(
        KEY,
        request.headers["webhook-id"],
        request.headers["webhook-timestamp"],
        request.headers["webhook-signature"],
        request.content,
        now=float(request.headers["webhook-timestamp"]),
    )

    messages = {
        line["msg"] for line in logs.lines if line.get("trace_id") == format(trace_id, "032x")
    }
    assert {"request", "webhook delivered"} <= messages, messages


# --- the resource: who names the deployment ---------------------------------
# `values-staging.yaml` exists to say which environment is reporting. A process
# that derives that attribute from APP_ENV — which stays "production"
# everywhere, being the framework's mode — files staging's telemetry under
# production, with every hop answering 200. Measured on this SDK: the attributes
# passed to `Resource.create` beat the ones its own detector reads from the
# environment, so the two the deployment owns are passed only as a FALLBACK.
# monkeypatch.setenv and not a fake: `Resource.create` reads the real process
# environment, and a fake would let the two halves of the decision disagree.


def test_the_deployment_names_its_own_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging")
    monkeypatch.delenv("OTEL_SERVICE_NAME", raising=False)
    resource = _resource("svc", "1.2.3", "production")
    assert resource.attributes["deployment.environment.name"] == "staging"
    assert resource.attributes["service.name"] == "svc"


def test_otel_service_name_wins_over_the_configured_name(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("OTEL_SERVICE_NAME", "named-by-the-deployment")
    monkeypatch.delenv("OTEL_RESOURCE_ATTRIBUTES", raising=False)
    name = _resource("svc", "1.2.3", "production").attributes["service.name"]
    assert name == "named-by-the-deployment"


def test_a_service_name_inside_the_resource_attributes_wins_too(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "service.name=named-there")
    monkeypatch.delenv("OTEL_SERVICE_NAME", raising=False)
    assert _resource("svc", "1.2.3", "production").attributes["service.name"] == "named-there"


def test_with_nothing_in_the_environment_the_process_names_itself(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("OTEL_RESOURCE_ATTRIBUTES", raising=False)
    monkeypatch.delenv("OTEL_SERVICE_NAME", raising=False)
    resource = _resource("svc", "1.2.3", "production")
    assert resource.attributes["service.name"] == "svc"
    assert resource.attributes["deployment.environment.name"] == "production"
    assert resource.attributes["service.version"] == "1.2.3"
