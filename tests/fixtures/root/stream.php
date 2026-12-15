<?php

// Flushes before the end: the response must start before the script ends.
echo "first\n";
flush();
usleep((int) ($_GET['sleep'] ?? 200_000));
echo "second\n";
