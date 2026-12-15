<?php

// hyperphp worker: the same loop as Symfony's FrankenPhpWorkerRunner.

use App\Kernel;
use Symfony\Component\Dotenv\Dotenv;
use Symfony\Component\HttpFoundation\Request;

require dirname(__DIR__).'/vendor/autoload.php';

(new Dotenv())->bootEnv(dirname(__DIR__).'/.env');

$kernel = new Kernel($_SERVER['APP_ENV'], (bool) $_SERVER['APP_DEBUG']);

ignore_user_abort(true);
$server = array_filter($_SERVER, static fn (string $key) => !str_starts_with($key, 'HTTP_'), \ARRAY_FILTER_USE_KEY);
$server['APP_RUNTIME_MODE'] = 'web=1&worker=1';

$handler = static function () use ($kernel, $server): void {
    $_SERVER += $server;
    $request = Request::createFromGlobals();
    $response = $kernel->handle($request);

    try {
        $response->send();
    } finally {
        $kernel->terminate($request, $response);
    }
};

while (hyperphp_handle_request($handler)) {
    if (($gc = gc_status())['roots'] >= $gc['threshold'] / 2) {
        gc_collect_cycles();
    }
    memory_reset_peak_usage();
}
