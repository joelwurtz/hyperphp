<?php

set_time_limit(1);
$start = microtime(true);
while (true) {
    if (microtime(true) - $start > 10) {
        break;
    }
}
echo 'not reached';
