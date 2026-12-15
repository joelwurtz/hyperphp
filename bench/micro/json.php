<?php

$items = [];
for ($i = 0; $i < 200; $i++) {
    $items[] = ['id' => $i, 'name' => "item $i", 'tags' => ['a', 'b', 'c'], 'price' => $i * 1.5];
}
header('Content-Type: application/json');
echo json_encode(['items' => $items, 'uri' => $_SERVER['REQUEST_URI']]);
