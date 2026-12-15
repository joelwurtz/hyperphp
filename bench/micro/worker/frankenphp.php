<?php

// The same worker as hyperphp.php, for FrankenPHP.

ignore_user_abort(true);

$root = dirname(__DIR__);
$handler = static function () use ($root): void {
    header('X-Worker: 1');
    require $root . parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
};

while (frankenphp_handle_request($handler)) {
}
