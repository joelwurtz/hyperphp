<?php

header('X-Answer: 42');
echo json_encode([
    'all' => getallheaders(),
    'apache' => apache_request_headers(),
    'response' => apache_response_headers(),
]);
