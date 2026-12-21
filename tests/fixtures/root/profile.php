<?php

function spin(float $until): int
{
    $n = 0;
    while (microtime(true) < $until) {
        $n++;
    }

    return $n;
}

spin(microtime(true) + 0.2);
echo 'done';
