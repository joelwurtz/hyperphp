<?php

// The classes of Symfony the traces read the route from, reduced to what they use.
namespace Symfony\Component\HttpFoundation {
    class ParameterBag
    {
        public function __construct(protected array $parameters = [])
        {
        }

        public function set(string $key, mixed $value): void
        {
            $this->parameters[$key] = $value;
        }
    }

    class Request
    {
        public ParameterBag $attributes;

        public function __construct()
        {
            $this->attributes = new ParameterBag();
        }
    }
}

namespace Symfony\Component\HttpKernel {
    use Symfony\Component\HttpFoundation\Request;

    class HttpKernel
    {
        public function handle(Request $request, int $type = 1): string
        {
            if ($type === 1) {
                $request->attributes->set('_route', 'app_trace');
                // A sub-request, as a fragment renders: its route is not the one of the request.
                $sub = new Request();
                $sub->attributes->set('_route', 'app_fragment');
                $this->handle($sub, 2);
                traced_work();
            }

            return 'handled';
        }
    }
}

namespace {
    function traced_work(): void
    {
        usleep(1000);
        try {
            traced_failure();
        } catch (RuntimeException) {
        }
    }

    function traced_failure(): void
    {
        throw new RuntimeException('caught');
    }

    $request = new Symfony\Component\HttpFoundation\Request();
    echo (new Symfony\Component\HttpKernel\HttpKernel())->handle($request);
}
