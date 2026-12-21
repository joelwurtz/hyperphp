<?php

// Swoole server of the micro benchmark: the scripts of micro/, written for its request and
// response objects (Swoole runs in the CLI SAPI: no echo, header() or $_SERVER per request).
// SWOOLE_MODE=process: a master process hands each request to a worker (SWOOLE_BASE: each worker
// accepts its own connections). SWOOLE_HOOK=1 turns the blocking functions (usleep...) into coroutine switches.

use Swoole\Http\Request;
use Swoole\Http\Response;
use Swoole\Http\Server;

$root = dirname(__DIR__);
$server = new Server('127.0.0.1', (int) getenv('PORT'), getenv('SWOOLE_MODE') === 'process' ? SWOOLE_PROCESS : SWOOLE_BASE);
$server->set([
    'worker_num' => (int) getenv('WORKERS'),
    'hook_flags' => getenv('SWOOLE_HOOK') === '1' ? SWOOLE_HOOK_ALL : 0,
    'enable_static_handler' => true,
    'document_root' => $root,
    'static_handler_locations' => ['/static.txt'],
    'http_compression' => false,
    'log_level' => SWOOLE_LOG_WARNING,
    'pid_file' => getenv('PID_FILE'),
]);

$server->on('request', static function (Request $request, Response $response): void {
    $response->header('X-Worker', '1');
    switch ($request->server['request_uri']) {
        case '/hello.php':
            $response->end('Hello, World!');
            break;
        case '/json.php':
            $items = [];
            for ($i = 0; $i < 200; $i++) {
                $items[] = ['id' => $i, 'name' => "item $i", 'tags' => ['a', 'b', 'c'], 'price' => $i * 1.5];
            }
            $response->header('Content-Type', 'application/json');
            $response->end(json_encode(['items' => $items, 'uri' => $request->server['request_uri']]));
            break;
        case '/sleep.php':
            usleep(10_000);
            $response->end('slept');
            break;
        case '/info.php':
            $response->end(PHP_SAPI . ' ' . PHP_VERSION . ' ' . (PHP_ZTS ? 'zts' : 'nts') . ' opcache=' . (int) (function_exists('opcache_get_status') && (opcache_get_status(false)['opcache_enabled'] ?? false)) . ' jit=' . ini_get('opcache.jit') . ' swoole=' . SWOOLE_VERSION . ' mode=' . (getenv('SWOOLE_MODE') ?: 'base') . ' hook=' . getenv('SWOOLE_HOOK'));
            break;
        default:
            $response->status(404);
            $response->end();
    }
});

$server->start();
