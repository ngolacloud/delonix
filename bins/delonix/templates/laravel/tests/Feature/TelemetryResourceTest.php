<?php

namespace Tests\Feature;

use App\Telemetry\TracerProviderFactory;
use Tests\TestCase;

/**
 * `artifacts/values-staging.yaml` exists to say which environment is reporting.
 * A process that derives that attribute from APP_ENV — which stays `production`
 * everywhere, being the framework's mode — files staging's telemetry under
 * production while every hop answers 200.
 *
 * Measured on this SDK: `merge` lets the ARGUMENT win, and the default resource
 * carries `service.name = unknown_service:php`. So the attributes this process
 * owns go in the argument, and the two the DEPLOYMENT owns are left out of it
 * whenever the environment names them.
 *
 * The environment is set twice on purpose: in Laravel's config, which is where
 * this class reads the decision from (`.env` and `config:cache` both work), and
 * in the real process environment, which is where the SDK's own detector reads
 * the values. In production both are the same place.
 */
final class TelemetryResourceTest extends TestCase
{
    /** @var list<string> */
    private array $touched = [];

    protected function tearDown(): void
    {
        foreach ($this->touched as $name) {
            putenv($name);
            unset($_SERVER[$name], $_ENV[$name]);
        }
        $this->touched = [];
        parent::tearDown();
    }

    private function env(string $name, string $value): void
    {
        $this->touched[] = $name;
        putenv("$name=$value");
        $_SERVER[$name] = $value;
    }

    /** @return array<string, mixed> */
    private function service(string $resourceAttributes = '', string $serviceName = ''): array
    {
        if ($resourceAttributes !== '') {
            $this->env('OTEL_RESOURCE_ATTRIBUTES', $resourceAttributes);
        }
        if ($serviceName !== '') {
            $this->env('OTEL_SERVICE_NAME', $serviceName);
        }
        config(['app.env' => 'production']);

        return [
            'name' => 'svc',
            'version' => '1.2.3',
            'otel' => [
                'resource_attributes' => $resourceAttributes,
                'service_name' => $serviceName,
            ],
        ];
    }

    public function test_the_deployment_names_its_own_environment(): void
    {
        $attributes = TracerProviderFactory::resource(
            $this->service('deployment.environment.name=staging,team=platform')
        )->getAttributes();

        $this->assertSame('staging', $attributes->get('deployment.environment.name'));
        $this->assertSame('svc', $attributes->get('service.name'));
        $this->assertSame('platform', $attributes->get('team'));
    }

    public function test_otel_service_name_wins_over_the_configured_name(): void
    {
        $attributes = TracerProviderFactory::resource(
            $this->service('', 'named-by-the-deployment')
        )->getAttributes();

        $this->assertSame('named-by-the-deployment', $attributes->get('service.name'));
    }

    public function test_a_service_name_inside_the_resource_attributes_wins_too(): void
    {
        $attributes = TracerProviderFactory::resource(
            $this->service('service.name=named-there')
        )->getAttributes();

        $this->assertSame('named-there', $attributes->get('service.name'));
    }

    public function test_with_nothing_in_the_environment_the_process_names_itself(): void
    {
        $attributes = TracerProviderFactory::resource($this->service())->getAttributes();

        $this->assertSame('svc', $attributes->get('service.name'));
        $this->assertSame('production', $attributes->get('deployment.environment.name'));
        $this->assertSame('1.2.3', $attributes->get('service.version'));
    }
}
