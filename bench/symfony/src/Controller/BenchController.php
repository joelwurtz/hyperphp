<?php

namespace App\Controller;

use App\Entity\Product;
use Doctrine\ORM\EntityManagerInterface;
use Doctrine\ORM\Tools\Pagination\Paginator;
use Symfony\Bundle\FrameworkBundle\Controller\AbstractController;
use Symfony\Component\HttpFoundation\JsonResponse;
use Symfony\Component\HttpFoundation\Request;
use Symfony\Component\HttpFoundation\Response;
use Symfony\Component\Routing\Attribute\Route;

final class BenchController extends AbstractController
{
    #[Route('/hello', name: 'hello')]
    public function hello(): Response
    {
        return new Response('Hello World');
    }

    #[Route('/api/products', name: 'api_products')]
    public function api(Request $request): JsonResponse
    {
        return $this->json(['page' => $request->query->getInt('page', 1), 'items' => $this->products()]);
    }

    #[Route('/products', name: 'products')]
    public function page(): Response
    {
        return $this->render('products.html.twig', ['products' => $this->products()]);
    }

    /** One row by its primary key, as JSON. */
    #[Route('/db/product/{id}', name: 'db_product')]
    public function dbProduct(EntityManagerInterface $em, int $id): JsonResponse
    {
        $product = $em->find(Product::class, $id) ?? throw $this->createNotFoundException();

        return $this->json([
            'id' => $product->id,
            'name' => $product->name,
            'category' => $product->category->id,
            'price' => $product->price,
            'description' => $product->description,
        ]);
    }

    /** A page of a list: the products of a category, with their category, and the count of pages. */
    #[Route('/db/products', name: 'db_products')]
    public function dbProducts(EntityManagerInterface $em, Request $request): Response
    {
        $query = $em->createQueryBuilder()
            ->select('p', 'c')
            ->from(Product::class, 'p')
            ->join('p.category', 'c')
            ->where('c.id = :category')
            ->andWhere('p.price >= :min')
            ->orderBy('p.price', 'ASC')
            ->setParameter('category', $request->query->getInt('category', 7))
            ->setParameter('min', '100')
            ->setFirstResult(($request->query->getInt('page', 3) - 1) * 20)
            ->setMaxResults(20)
            ->getQuery();
        $products = new Paginator($query, fetchJoinCollection: false);

        return $this->render('db_products.html.twig', [
            'products' => $products,
            'pages' => (int) ceil(\count($products) / 20),
        ]);
    }

    /** What the server runs PHP with: compare it between servers before comparing their numbers. */
    #[Route('/runtime', name: 'runtime')]
    public function runtime(): JsonResponse
    {
        $status = \function_exists('opcache_get_status') ? opcache_get_status(false) : false;

        return $this->json([
            'sapi' => \PHP_SAPI,
            'php' => \PHP_VERSION.(\PHP_ZTS ? ' zts' : ' nts'),
            'php_ini' => php_ini_loaded_file(),
            'opcache' => $status['opcache_enabled'] ?? false,
            'opcache_memory' => ini_get('opcache.memory_consumption'),
            'opcache_validate_timestamps' => ini_get('opcache.validate_timestamps'),
            'opcache_preload' => ini_get('opcache.preload') ?: null,
            'jit' => ini_get('opcache.jit'),
            'jit_on' => $status['jit']['on'] ?? false,
            'jit_buffer_used' => isset($status['jit']) ? $status['jit']['buffer_size'] - $status['jit']['buffer_free'] : null,
            'realpath_cache_size' => ini_get('realpath_cache_size'),
            'memory_limit' => ini_get('memory_limit'),
            'xdebug' => \extension_loaded('xdebug'),
            'apcu' => \extension_loaded('apcu'),
        ]);
    }

    /** @return list<array{id: int, name: string, price: float, tags: list<string>}> */
    private function products(): array
    {
        $products = [];
        for ($i = 1; $i <= 100; $i++) {
            $products[] = ['id' => $i, 'name' => "Product $i", 'price' => $i * 1.5, 'tags' => ['a', 'b', 'c']];
        }

        return $products;
    }
}
