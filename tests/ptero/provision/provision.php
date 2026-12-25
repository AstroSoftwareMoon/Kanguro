<?php
// Runs inside the Panel container: creates the user, node, ports and API keys the
// test needs, through the Panel's own services. Prints one JSON line.
require '/app/vendor/autoload.php';
$app = require '/app/bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

use Pterodactyl\Models\{Allocation, ApiKey, Egg, Location, Nest, Node, User};
use Pterodactyl\Services\Acl\Api\AdminAcl;

$ip = $argv[1];
$user = User::query()->first() ?? app(Pterodactyl\Services\Users\UserCreationService::class)->handle([
    'email' => 'admin@example.com', 'username' => 'admin', 'name_first' => 'A', 'name_last' => 'B', 'password' => 'Test-1234', 'root_admin' => true,
]);
$location = Location::query()->firstOrCreate(['short' => 'test'], ['long' => 'test']);
$node = Node::query()->first() ?? app(Pterodactyl\Services\Nodes\NodeCreationService::class)->handle([
    'name' => 'node1', 'description' => 't', 'location_id' => $location->id, 'scheme' => 'http', 'fqdn' => $ip, 'public' => true, 'behind_proxy' => false,
    'maintenance_mode' => false, 'memory' => 200000, 'memory_overallocate' => 0, 'disk' => 200000, 'disk_overallocate' => 0, 'upload_size' => 100,
    'daemonListen' => 8080, 'daemonSFTP' => 2022, 'daemonBase' => '/var/lib/pterodactyl/volumes',
]);
if (Allocation::query()->count() === 0) {
    app(Pterodactyl\Services\Allocations\AssignmentService::class)->handle($node, ['allocation_ip' => $ip, 'allocation_ports' => ['25565-25600', '19132']]);
}
foreach (glob('/provision/eggs/*.json') as $f) {
    $name = json_decode(file_get_contents($f), true)['name'];
    if (!Egg::query()->where('name', $name)->exists()) {
        app(Pterodactyl\Services\Eggs\Sharing\EggImporterService::class)->handle(new Illuminate\Http\UploadedFile($f, basename($f), 'application/json', null, true), Nest::query()->first()->id);
    }
}
$keys = app(Pterodactyl\Services\Api\KeyCreationService::class);
$perm = [];
foreach (AdminAcl::getResourceList() as $r) { $perm['r_' . $r] = 3; }
$enc = app(Illuminate\Contracts\Encryption\Encrypter::class);
$make = fn (int $t, array $p) => (function ($k) use ($enc) { return $k->identifier . $enc->decrypt($k->token); })($keys->setKeyType($t)->handle(['memo' => 'test', 'user_id' => $user->id, 'allowed_ips' => []], $p));
echo json_encode([
    'app' => $make(ApiKey::TYPE_APPLICATION, $perm), 'client' => $make(ApiKey::TYPE_ACCOUNT, []), 'user' => $user->id, 'node' => $node->id,
    'eggs' => Egg::query()->pluck('id', 'name'), 'ports' => Allocation::query()->pluck('id', 'port'), 'config' => $node->getYamlConfiguration(),
]), "\n";
