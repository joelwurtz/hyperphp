<?php

namespace App\Entity;

use Doctrine\DBAL\Types\Types;
use Doctrine\ORM\Mapping as ORM;

#[ORM\Entity]
#[ORM\Index(columns: ['category_id', 'price'])]
class Product
{
    #[ORM\Id, ORM\GeneratedValue, ORM\Column]
    public ?int $id = null;

    public function __construct(
        #[ORM\ManyToOne, ORM\JoinColumn(nullable: false)]
        public Category $category,
        #[ORM\Column(length: 200)]
        public string $name,
        #[ORM\Column(type: Types::TEXT)]
        public string $description,
        #[ORM\Column(type: Types::DECIMAL, precision: 10, scale: 2)]
        public string $price,
        #[ORM\Column]
        public \DateTimeImmutable $createdAt,
    ) {
    }
}
