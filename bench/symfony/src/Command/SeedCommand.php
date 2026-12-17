<?php

namespace App\Command;

use App\Entity\Category;
use App\Entity\Product;
use Doctrine\ORM\EntityManagerInterface;
use Doctrine\ORM\Tools\SchemaTool;
use Symfony\Component\Console\Attribute\AsCommand;
use Symfony\Component\Console\Style\SymfonyStyle;

/** Creates the schema and fills it: 20 categories of 500 products. */
#[AsCommand('app:seed')]
final class SeedCommand
{
    public function __construct(private readonly EntityManagerInterface $em)
    {
    }

    public function __invoke(SymfonyStyle $io): int
    {
        $schema = new SchemaTool($this->em);
        $metadata = $this->em->getMetadataFactory()->getAllMetadata();
        $schema->dropSchema($metadata);
        $schema->createSchema($metadata);

        mt_srand(42);
        for ($c = 1; $c <= 20; $c++) {
            $category = new Category("Category $c");
            $this->em->persist($category);
            for ($p = 1; $p <= 500; $p++) {
                $this->em->persist(new Product(
                    $category,
                    "Product $c-$p",
                    str_repeat("Description of the product $c-$p. ", 8),
                    sprintf('%d.%02d', mt_rand(1, 999), mt_rand(0, 99)),
                    new \DateTimeImmutable('2026-01-01 +'.mt_rand(0, 300).' days'),
                ));
            }
            $this->em->flush();
            $this->em->clear();
        }
        $io->success('10 000 products in 20 categories');

        return 0;
    }
}
