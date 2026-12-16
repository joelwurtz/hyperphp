<?php

header('HTTP/1.1 ' . ($_GET['code'] ?? '399') . ' Choose Your Own Adventure');
if (isset($_GET['redirect'])) {
    // A redirection changes a code outside of 3xx to 302, which drops the reason phrase.
    header('Location: /');
}
echo 'reason';
