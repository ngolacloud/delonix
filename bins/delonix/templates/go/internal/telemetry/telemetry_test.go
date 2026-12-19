package telemetry

import (
	"context"
	"os"
	"testing"
)

// value reads one attribute off the resource newResource builds for the given
// environment. os.Getenv and not a fake: resource.WithFromEnv reads the real
// process environment, so a fake getenv would let the two halves of the
// decision disagree and the test would prove nothing.
func value(t *testing.T, service, version, env, key string) string {
	t.Helper()
	res, err := newResource(context.Background(), os.Getenv, service, version, env)
	if err != nil {
		t.Fatalf("newResource: %v", err)
	}
	for _, kv := range res.Attributes() {
		if string(kv.Key) == key {
			return kv.Value.AsString()
		}
	}
	return ""
}

// The one that matters: values-staging.yaml exists to say which environment is
// reporting. A process that derives that attribute from APP_ENV — which stays
// "production" everywhere, being the framework's mode — silently files staging's
// telemetry under production.
func TestTheDeploymentNamesItsOwnEnvironment(t *testing.T) {
	t.Setenv("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging")
	if got := value(t, "svc", "1.2.3", "production", "deployment.environment.name"); got != "staging" {
		t.Fatalf("deployment.environment.name = %q, want staging (APP_ENV must not override it)", got)
	}
}

func TestOtelServiceNameWinsOverTheConfiguredName(t *testing.T) {
	t.Setenv("OTEL_SERVICE_NAME", "named-by-the-deployment")
	if got := value(t, "svc", "1.2.3", "production", "service.name"); got != "named-by-the-deployment" {
		t.Fatalf("service.name = %q, want named-by-the-deployment", got)
	}
}

func TestAServiceNameInsideTheResourceAttributesWinsToo(t *testing.T) {
	t.Setenv("OTEL_RESOURCE_ATTRIBUTES", "service.name=named-there")
	if got := value(t, "svc", "1.2.3", "production", "service.name"); got != "named-there" {
		t.Fatalf("service.name = %q, want named-there", got)
	}
}

// With nothing in the environment the process still names itself, or every
// destination shows `unknown_service` and an environment of nothing.
func TestWithNothingInTheEnvironmentTheProcessNamesItself(t *testing.T) {
	t.Setenv("OTEL_RESOURCE_ATTRIBUTES", "")
	t.Setenv("OTEL_SERVICE_NAME", "")
	for key, want := range map[string]string{
		"service.name":                "svc",
		"service.version":             "1.2.3",
		"deployment.environment.name": "production",
	} {
		if got := value(t, "svc", "1.2.3", "production", key); got != want {
			t.Errorf("%s = %q, want %q", key, got, want)
		}
	}
}
