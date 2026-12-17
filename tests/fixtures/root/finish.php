<?php

echo 'sent';
var_dump(fastcgi_finish_request());
usleep(1_500_000);
echo 'dropped';
