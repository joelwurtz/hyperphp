<?php

// Each request starts from a clean engine: declaring again must not fail.
function declared_each_request(): string
{
    return 'ok';
}

class DeclaredEachRequest {}

$GLOBALS['counter'] = ($GLOBALS['counter'] ?? 0) + 1;
echo declared_each_request() . ':' . $GLOBALS['counter'];
