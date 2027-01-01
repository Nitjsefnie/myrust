"""set_operation_cases.py OUTPUT CLIENT...: pairs of random geometries and what MySQL says of their union, difference, intersection and
symmetric difference. CLIENT is the command of a mysql client that reads statements."""

import math
import random
import subprocess
import sys

OPERATIONS = ("ST_UNION", "ST_DIFFERENCE", "ST_INTERSECTION", "ST_SYMDIFFERENCE")
COUNT = 700


def text_of(points):
    """A list of points in parentheses."""
    return "(" + ",".join(f"{x:.12g} {y:.12g}" for x, y in points) + ")"


class Shapes:
    """Random shapes on a grid, so that they touch and run along each other often."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        self.step = self.random.choice([1, 1, 1, 0.5, 0.1, 1 / 3])

    def point(self):
        """A point of the grid."""
        return self.random.randint(0, 10) * self.step, self.random.randint(0, 10) * self.step

    def line(self):
        """Some points, no two the same in a row."""
        points = [self.point()]
        for _ in range(self.random.randint(1, 5)):
            point = self.point()
            if point != points[-1]:
                points.append(point)
        return points if len(points) > 1 else self.line()

    def ring(self):
        """A rectangle, or points round a centre in the order of their angles."""
        if self.random.random() < 0.35:
            (left, low), (right, high) = self.point(), self.point()
            if left == right or low == high:
                return self.ring()
            return [(left, low), (right, low), (right, high), (left, high), (left, low)]
        x, y = self.point()
        x, y = x + 0.37 * self.step, y + 0.41 * self.step
        by_angle = {}
        for _ in range(self.random.randint(3, 9)):
            point = self.point()
            by_angle.setdefault(round(math.atan2(point[1] - y, point[0] - x), 9), point)
        points = [by_angle[angle] for angle in sorted(by_angle)]
        angles = sorted(by_angle)
        gaps = [b - a for a, b in zip(angles, angles[1:] + [angles[0] + 2 * math.pi])]
        if len(points) < 3 or max(gaps) > math.pi - 0.01:
            return self.ring()
        return points + points[:1]

    def polygon(self):
        """A ring, now and then with a hole in a large rectangle."""
        if self.random.random() < 0.3:
            size = 12 * self.step
            outer = [(-self.step, -self.step), (size, -self.step), (size, size), (-self.step, size), (-self.step, -self.step)]
            return f"({text_of(outer)},{text_of(self.ring())})"
        return f"({text_of(self.ring())})"

    def geometry(self, kind):
        """The text of a geometry of a kind."""
        several = range(self.random.randint(1, 3))
        if kind == "POINT":
            return "POINT" + text_of([self.point()])
        if kind == "LINESTRING":
            return "LINESTRING" + text_of(self.line())
        if kind == "POLYGON":
            return "POLYGON" + self.polygon()
        if kind == "MULTIPOINT":
            return "MULTIPOINT" + text_of([self.point() for _ in range(self.random.randint(1, 6))])
        if kind == "MULTILINESTRING":
            return "MULTILINESTRING(" + ",".join(text_of(self.line()) for _ in several) + ")"
        if kind == "MULTIPOLYGON":
            # Side by side, so that the whole is valid
            parts = []
            for i in several:
                ring = [(x + 11 * i * self.step, y) for x, y in self.ring()]
                parts.append(f"({text_of(ring)})")
            return "MULTIPOLYGON(" + ",".join(parts) + ")"
        kinds = ["POINT", "LINESTRING", "POLYGON"]
        parts = [self.geometry(self.random.choice(kinds)) for _ in several]
        return "GEOMETRYCOLLECTION(" + ",".join(parts) + ")"


def main():
    """Writes the file."""
    kinds = ["POINT", "LINESTRING", "POLYGON", "POLYGON", "MULTIPOINT", "MULTILINESTRING", "MULTIPOLYGON"]
    kinds += ["GEOMETRYCOLLECTION"]
    pairs = []
    for seed in range(COUNT):
        shapes = Shapes(seed)
        if seed % 2:
            kind = [shapes.random.choice(["POLYGON", "POLYGON", "MULTIPOLYGON"]) for _ in range(2)]
        else:
            kind = [shapes.random.choice(kinds) for _ in range(2)]
        pairs.append([shapes.geometry(k) for k in kind])
    statements = []
    for first, second in pairs:
        arguments = f"ST_GEOMFROMTEXT('{first}'), ST_GEOMFROMTEXT('{second}')"
        statements += [f"SELECT 'case', ST_ASTEXT({name}({arguments}));" for name in OPERATIONS]
    run = subprocess.run(
        sys.argv[2:] + ["-N", "-B", "-f"], input="\n".join(statements), capture_output=True, text=True, check=False
    )
    errors = {int(line.split(" at line ")[1].split(":")[0]) for line in run.stderr.splitlines() if " at line " in line}
    found = iter(run.stdout.splitlines())
    answers = ["error" if i + 1 in errors else next(found).split("\t")[1] for i in range(len(statements))]
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        for i, pair in enumerate(pairs):
            print(*pair, *answers[4 * i:4 * i + 4], sep="\t", file=out)


if __name__ == "__main__":
    main()
