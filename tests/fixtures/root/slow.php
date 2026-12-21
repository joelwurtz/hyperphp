<?php

function spin(float $seconds): void
{
    $end = microtime(true) + $seconds;
    while (microtime(true) < $end) {
    }
}

class Report
{
    public function build(float $seconds): string
    {
        spin($seconds);

        return 'done';
    }
}

echo (new Report())->build((float) ($_GET['s'] ?? 1));
