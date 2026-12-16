<?php

// The front controller: every request that is neither `/api/hello` nor a file of this directory.
header('Content-Type: text/plain');
printf("Hello from PHP %s (%s)\n", PHP_VERSION, PHP_SAPI);
printf("%s %s from %s\n", $_SERVER['REQUEST_METHOD'], $_SERVER['REQUEST_URI'], $_SERVER['REMOTE_ADDR'] ?? '?');
