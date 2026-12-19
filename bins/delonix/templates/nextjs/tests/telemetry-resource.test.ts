import { afterEach, expect, it, vi } from "vitest";
import { telemetryResource } from "@/lib/server/telemetry";

// `artifacts/values-staging.yaml` exists to say which environment is reporting.
// A process that derives that attribute from APP_ENV — which stays "production"
// everywhere, being the framework's mode — files staging's telemetry under
// production, with every hop answering 200. `resourceFromAttributes` reads
// nothing from the environment, so without the SDK's env detector merged over
// it that overlay had no effect at all.
//
// vi.stubEnv and not an injected fake: the detector reads the real process
// environment, and a fake would let the two halves of the decision disagree.

const options = { serviceName: "svc", version: "1.2.3", environment: "production" };

async function attributes(): Promise<Record<string, unknown>> {
  const resource = telemetryResource(options);
  await resource.waitForAsyncAttributes?.();
  return resource.attributes;
}

afterEach(() => vi.unstubAllEnvs());

it("the deployment names its own environment, and APP_ENV does not override it", async () => {
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging,team=platform");
  vi.stubEnv("OTEL_SERVICE_NAME", "");
  const attrs = await attributes();
  expect(attrs["deployment.environment.name"]).toBe("staging");
  expect(attrs["service.name"]).toBe("svc");
  expect(attrs["team"]).toBe("platform");
});

it("OTEL_SERVICE_NAME wins over the configured service name", async () => {
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", "");
  vi.stubEnv("OTEL_SERVICE_NAME", "named-by-the-deployment");
  expect((await attributes())["service.name"]).toBe("named-by-the-deployment");
});

it("with nothing in the environment the process names itself", async () => {
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", "");
  vi.stubEnv("OTEL_SERVICE_NAME", "");
  const attrs = await attributes();
  expect(attrs["service.name"]).toBe("svc");
  expect(attrs["deployment.environment.name"]).toBe("production");
  expect(attrs["service.version"]).toBe("1.2.3");
});
