<?php

// As Symfony's `BinaryFileResponse` does when it trusts `X-Sendfile-Type`.
$type = $_SERVER['HTTP_X_SENDFILE_TYPE'] ?? null;
header('Content-Type: application/octet-stream');
header('Content-Disposition: attachment; filename="file.txt"');
header('Set-Cookie: a=1', false);
header('Set-Cookie: b=2', false);
if ($type !== null) {
    header($type . ': ' . $_GET['path']);
} else {
    echo 'php';
}
