<?php

echo isset($_SERVER['PATH']) && getenv('PATH') === $_SERVER['PATH'] ? 'yes' : 'no';
