<?php

echo str_repeat('a', (int) ($_GET['size'] ?? 1_000_000));
