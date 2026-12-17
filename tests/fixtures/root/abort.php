<?php

// php-fpm ends a script whose client went away, unless it ignores it.
ignore_user_abort(false);
for ($i = 0; $i < 40; $i++) {
    echo str_repeat('x', 8192);
    flush();
    usleep(50_000);
}
file_put_contents($_GET['file'], 'finished');
