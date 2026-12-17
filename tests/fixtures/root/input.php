<?php

try {
    $result = 'read ' . strlen(file_get_contents('php://input'));
} catch (RuntimeException $e) {
    $result = $e->getMessage();
}
file_put_contents($_GET['file'], $result);
