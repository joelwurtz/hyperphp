<?php

// Swoole server of the Symfony benchmark: the same loop as hyperphp.php, with the request and the
// response converted from and to the objects of Swoole, as the runtime/swoole bridge does. One
// kernel per worker process and no coroutines: the kernel and Doctrine are not safe for requests
// that interleave.

use App\Kernel;
use Swoole\Http\Request as SwooleRequest;
use Swoole\Http\Response as SwooleResponse;
use Swoole\Http\Server;
use Symfony\Component\Dotenv\Dotenv;
use Symfony\Component\HttpFoundation\Request;

require dirname(__DIR__).'/vendor/autoload.php';

(new Dotenv())->bootEnv(dirname(__DIR__).'/.env');

$env = array_filter($_SERVER, static fn ($value) => \is_string($value));
$env['APP_RUNTIME_MODE'] = 'web=1&worker=1';
$env['SCRIPT_FILENAME'] = __FILE__;
$env['SCRIPT_NAME'] = $env['PHP_SELF'] = '/index.php';
unset($env['argv'], $env['argc']);

$server = new Server('127.0.0.1', (int) getenv('PORT'), getenv('SWOOLE_MODE') === 'process' ? SWOOLE_PROCESS : SWOOLE_BASE);
$server->set([
    'worker_num' => (int) getenv('WORKERS'),
    'enable_coroutine' => false,
    'hook_flags' => 0,
    'http_compression' => false,
    'log_level' => SWOOLE_LOG_WARNING,
    'pid_file' => getenv('PID_FILE'),
]);

$kernel = null;
$server->on('workerStart', static function () use (&$kernel): void {
    $kernel = new Kernel($_SERVER['APP_ENV'], (bool) $_SERVER['APP_DEBUG']);
    $kernel->boot();
});

$server->on('request', static function (SwooleRequest $swooleRequest, SwooleResponse $swooleResponse) use (&$kernel, $env): void {
    $server = $env;
    foreach ($swooleRequest->server as $key => $value) {
        $server[strtoupper($key)] = $value;
    }
    foreach ($swooleRequest->header ?? [] as $name => $value) {
        $server['HTTP_'.strtoupper(str_replace('-', '_', $name))] = $value;
    }
    $server['REQUEST_URI'] .= isset($server['QUERY_STRING']) && '' !== $server['QUERY_STRING'] ? '?'.$server['QUERY_STRING'] : '';

    $request = new Request($swooleRequest->get ?? [], $swooleRequest->post ?? [], [], $swooleRequest->cookie ?? [], $swooleRequest->files ?? [], $server, $swooleRequest->rawContent() ?: null);
    $response = $kernel->handle($request);

    try {
        $swooleResponse->status($response->getStatusCode());
        foreach ($response->headers->allPreserveCaseWithoutCookies() as $name => $values) {
            $swooleResponse->header($name, $values);
        }
        foreach ($response->headers->getCookies() as $cookie) {
            $swooleResponse->header('Set-Cookie', (string) $cookie);
        }
        $swooleResponse->end($response->getContent());
    } finally {
        $kernel->terminate($request, $response);
    }

    if (($gc = gc_status())['roots'] >= $gc['threshold'] / 2) {
        gc_collect_cycles();
    }
    memory_reset_peak_usage();
});

$server->start();
