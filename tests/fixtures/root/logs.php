<?php

// As Monolog writes its records, to php://stderr.
$stderr = fopen('php://stderr', 'a');
fwrite($stderr, "[2026-12-17T10:00:00+00:00] app.ERROR: payment failed {\"order\":42} []\n");
fwrite($stderr, '{"message":"slow query","level":300,"level_name":"WARNING","channel":"doctrine"}' . "\n");
fwrite($stderr, 'written in ');
fwrite($stderr, "two parts\nnot ended");
// As Symfony's logger does without Monolog.
error_log('[critical] Uncaught PHP Exception');
echo 'logged';
