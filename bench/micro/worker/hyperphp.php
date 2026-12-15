<?php

// Worker of the micro benchmark: runs the script of the URL for each request, without the start
// up and shut down of a PHP request.

$root = dirname(__DIR__);
$handler = static function () use ($root): void {
    header('X-Worker: 1');
    require $root . parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
};

while (hyperphp_handle_request($handler)) {
}
