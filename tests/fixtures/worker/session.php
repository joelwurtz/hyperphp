<?php

// Set once while the worker boots, for every request.
session_set_save_handler(new class extends SessionHandler {
    public function read(string $id): string
    {
        return 'from|s:4:"boot";';
    }

    public function write(string $id, string $data): bool
    {
        return true;
    }
});

while (hyperphp_handle_request(static function (): void {
    session_start();
    echo ini_get('session.save_handler') . ' ' . ($_SESSION['from'] ?? 'files');
})) {
}
