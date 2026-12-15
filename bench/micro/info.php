<?php

echo PHP_SAPI, ' ', PHP_VERSION, ' ', PHP_ZTS ? 'zts' : 'nts', ' opcache=', (int) (function_exists('opcache_get_status') && (opcache_get_status(false)['opcache_enabled'] ?? false)), ' jit=', ini_get('opcache.jit');
