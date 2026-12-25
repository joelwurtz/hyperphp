<?php

// Booted once per worker: `$count` and `$boot` survive from one request to the next.
$count = 0;
// Set while the worker boots: it stays for every request.
ini_set('precision', '10');
$boot = bin2hex(random_bytes(4));
echo "worker booted at {$_SERVER['REQUEST_URI']}\n";
// As frameworks do: warnings become exceptions.
set_error_handler(static function (int $level, string $message): bool {
    throw new ErrorException($message, 0, $level);
}, E_WARNING);

// Runs at the end of the script, not of each request.
register_shutdown_function(static function (): void {
    error_log('shutdown function of the boot');
});

final class FatalSession extends SessionHandler
{
    public function write(string $id, string $data): bool
    {
        out_of_memory();
    }
}

final class FatalDestructor
{
    public function __destruct()
    {
        out_of_memory();
    }
}

// A fatal error, which no code can catch.
function out_of_memory(): never
{
    ini_set('memory_limit', '16M');
    str_repeat('a', 64 * 1024 * 1024);
    exit;
}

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
        case '/session':
            session_start();
            $_SESSION['n'] = ($_SESSION['n'] ?? 0) + 1;
            echo json_encode(['id' => session_id(), 'n' => $_SESSION['n']]);
            break;
        case '/session-id':
            echo json_encode(['status' => session_status(), 'id' => session_id(), 'boot' => $boot]);
            break;
        case '/fatal-session':
            session_set_save_handler(new FatalSession(), false);
            session_start();
            $_SESSION['n'] = 1;
            echo 'sent';
            break;
        case '/fatal-header':
            header_register_callback(out_of_memory(...));
            break;
        case '/fatal-output':
            ob_start(static fn (string $buffer): string => out_of_memory());
            echo 'lost';
            break;
        case '/fatal-destructor':
            $_GET['object'] = new FatalDestructor();
            echo 'sent';
            break;
        case '/fatal-shutdown':
            register_shutdown_function(out_of_memory(...));
            break;
        case '/shutdown':
            register_shutdown_function(static function (string $name): void {
                echo " $name";
                register_shutdown_function(static function (): void {
                    echo ' nested';
                });
            }, 'first');
            echo 'handler';
            break;
        case '/shutdown-exception':
            register_shutdown_function(static fn () => throw new RuntimeException('in shutdown'));
            break;
        case '/fds':
            file_get_contents('php://input');
            echo count(scandir('/proc/self/fd'));
            break;
        case '/files':
            echo json_encode(array_keys($_FILES));
            break;
        case '/vars':
            echo count($_GET);
            break;
        case '/late-header':
            echo 'x';
            header('X-Late: 1');
            break;
        case '/putenv':
            $before = getenv('HYPERPHP_LEAK');
            putenv('HYPERPHP_LEAK=yes');
            echo json_encode($before);
            break;
        case '/memory':
            echo memory_get_usage();
            break;
        case '/leak':
            // Kept by the script, as a cache that grows.
            $GLOBALS['leak'][] = str_repeat('x', 1024 * 1024);
            echo json_encode(['boot' => $boot, 'count' => $count]);
            break;
        case '/finish':
            echo 'sent';
            fastcgi_finish_request();
            usleep(1_500_000);
            echo 'dropped';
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
