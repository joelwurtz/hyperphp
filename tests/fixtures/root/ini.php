<?php

header('Content-Type: application/json');
echo json_encode([
    'loaded' => php_ini_loaded_file(),
    'precision' => ini_get('precision'),
    'memory_limit' => ini_get('memory_limit'),
]);
