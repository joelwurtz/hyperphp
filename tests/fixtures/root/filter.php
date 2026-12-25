<?php

echo json_encode([
    'method' => filter_input(INPUT_SERVER, 'REQUEST_METHOD'),
    'header' => filter_input(INPUT_SERVER, 'HTTP_X_CUSTOM'),
    'server' => $_SERVER['HTTP_X_CUSTOM'],
    'get' => filter_input(INPUT_GET, 'a', FILTER_VALIDATE_INT),
]);
