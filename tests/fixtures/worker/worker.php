<?php

// Booted once per worker: `$count` and `$boot` survive from one request to the next.
$count = 0;
// Set while the worker boots: it stays for every request.
ini_set('precision', '10');
$boot = bin2hex(random_bytes(4));
echo "worker booted\n";

$handler = static function () use (&$count, $boot): void {
    $count++;

    switch (parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH)) {
        case '/fatal':
            echo 'before';
            undefined_function();
            break;
        case '/exception':
            throw new RuntimeException('boom');
        case '/caught':
            echo 'partial';
            throw new LogicException('caught by the script');
        case '/oom':
            ini_set('memory_limit', '16M');
            echo 'before';
            $data = str_repeat('a', 64 * 1024 * 1024);
            break;
        case '/exit':
            header('X-Exit: yes');
            echo 'bye';
            exit(0);
        case '/headers':
            header('X-Only-Here: 1');
            http_response_code(201);
            setcookie('c', 'v');
            echo 'headers';
            break;
        case '/timeout':
            set_time_limit(1);
            $start = microtime(true);
            while (microtime(true) - $start < 10) {
            }
            echo 'not reached';
            break;
        case '/ob':
            ob_start();
            echo 'buffered';
            break;
        case '/ini':
            ini_set('precision', '3');
            ini_set('memory_limit', '64M');
            echo ini_get('precision') . ' ' . ini_get('memory_limit');
            break;
        case '/sleep.php':
            usleep((int) ($_GET['us'] ?? 300_000));
            echo getmypid();
            break;
        case '/large':
            echo str_repeat('a', 200_000);
            break;
        default:
            header('Content-Type: application/json');
            echo json_encode([
                'count' => $count,
                'boot' => $boot,
                'pid' => getmypid(),
                'method' => $_SERVER['REQUEST_METHOD'],
                'uri' => $_SERVER['REQUEST_URI'],
                'script_name' => $_SERVER['SCRIPT_NAME'],
                'get' => $_GET,
                'post' => $_POST,
                'cookie' => $_COOKIE,
                'request' => $_REQUEST,
                'input' => file_get_contents('php://input'),
                'header' => $_SERVER['HTTP_X_CUSTOM'] ?? null,
                'precision' => ini_get('precision'),
                'memory_limit' => ini_get('memory_limit'),
            ]);
    }
};

while (true) {
    try {
        if (!hyperphp_handle_request($handler)) {
            break;
        }
    } catch (LogicException $e) {
        // The script goes on: the next call sends the response of this request.
        error_log('caught: ' . $e->getMessage());
        continue;
    }

    // Runs between two requests: its output belongs to no response.
    echo "between requests\n";
}
