<?php

$before = getenv('HYPERPHP_LEAK');
putenv('HYPERPHP_LEAK=' . ($_GET['v'] ?? 'yes'));
usleep((int) ($_GET['us'] ?? 0));
echo json_encode(['before' => $before, 'after' => getenv('HYPERPHP_LEAK')]);
