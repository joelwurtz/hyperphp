<?php

$input = file_get_contents('php://input');
echo json_encode([
    'length' => strlen($input),
    'md5' => md5($input),
    'files' => array_map(static fn (array $f): array => ['name' => $f['name'], 'size' => $f['size']], $_FILES),
]);
