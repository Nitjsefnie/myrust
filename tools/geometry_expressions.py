#!/usr/bin/env python3
"""Prints expressions on geometries, one a line, for expression_cases.py: crates/item/tests/geometries.tsv.

Usage: geometry_expressions.py
"""
from function_expressions import each

SHAPES = (
    "point(1 1)", "point(-5 2.5)", "multipoint((1 1),(2 3),(9 4))", "linestring(0 0,1.5 2,3 1,7.25 1.125)", "linestring(0 0,0 10,10 10,10 0,0 0)",
    "linestring(0 0,10 10,0 10,10 0)", "multilinestring((1 2,3 4),(5 6,7 8,5 6.5))", "polygon((0 0,10 0,10 10,0 10,0 0))",
    "polygon((0 0,0 10,10 10,10 0,0 0),(1 1,1 4,4 4,4 1,1 1))", "polygon((1 1,4 1,4 4,1 4,1 1))", "polygon((5 5,15 5,15 15,5 15,5 5))",
    "polygon((0 0,10 10,0 10,10 0,0 0))", "multipolygon(((0 0,0 1.5,1.25 1,0 0)),((5 5,5 6,6.1 6.3,5 5)))",
    "geometrycollection(point(20 20),linestring(1 1,5 9),polygon((3 3,3 4,4 4,3 3)))", "geometrycollection()",
)

GEOMETRY_TEXTS = (
    "POINT(1 2)", " point ( 1.50 -2e3 ) ", "point(1)", "point(1 1) x", "point(1,1)", "linestring(1 1)", "linestring(1 1,1 1)", "polygon((0 0,1 1,2 2))",
    "polygon((0 0,1 1,2 2,0 1))", "multipoint(1 2,3 4)", "multipoint((1 2),(3 4))", "multipoint(1 2,(3 4))", "geomcollection(point(1 1))",
    "geometrycollection empty", "geometrycollection(point(1 1),geometrycollection(linestring(1 1,2 2),geometrycollection()))", "", "circle(1 1)",
    "point(1e400 1)", "multipolygon(((0 0,0 1,1 1,0 0)),((5 5,5 6,6 6,5 5)))", "multilinestring((1 2,3 4),(5 6))",
)


SET_OPERATIONS = ("Union", "Intersection", "Difference", "SymDifference")

OF_SET_OPERATIONS = tuple(f"ST_AsText(ST_{o}({arguments}))" for o in SET_OPERATIONS for arguments in (
    "NULL, POINT(1, 1)", "POINT(1, 1), NULL", "NULL, 'abc'", "'abc', POINT(1, 1)", "POINT(1, 1), ''", "1, POINT(1, 1)",
    "ST_GeomFromText('point(1 1)', 4326), POINT(1, 1)", "ST_GeomFromText('point(1 1)', 4326), ST_GeomFromText('point(1 2)', 4326)",
    "ST_GeomFromText('linestring(-1e160 -1e160,1e160 1e160)'), ST_GeomFromText('linestring(1e160 0,-1e160 1)')",
    "ST_GeomFromText('geometrycollection(geometrycollection())'), ST_GeomFromText('geometrycollection()')",
))

# Zeros with a sign, and numbers that only a binary value can hold
OF_NUMBERS = tuple(f"ST_AsText(ST_{name}(ST_GeomFromText('{shape}')))" for name, shapes in (
    ("Centroid", ("point(-0 1)", "multipoint(-0 1)", "multipoint(-0 1,-0 1)", "linestring(-0 1,-0 2)", "linestring(-0 1,-0 1)")),
    ("ConvexHull", ("point(-0 1)", "multipoint(0 0,-0 0,0 0)", "linestring(0 0,-0 0,-0 -0)", "linestring(0 0,0 5,-0 0,0 5,-0 5,3 3)")),
) for shape in shapes) + (
    "ST_AsText(x'0000000001010000000000000000000000000000000000f07f')", "ST_AsText(x'0000000001070000000100000001010000000000000000000000000000000000f0ff')",
    "ST_AsText(x'000000000104000000020000000101000000000000000000f07f000000000000000001010000000000000000000000000000000000f87f')",
)

STRATEGIES = ("'end_flat'", "'END_Flat'", "'end_flat', 1", "'end_round'", "'end_round', 0", "'end_round', NULL", "'end_round', '7abc'", "'end_round', 65537",
              "'join_miter', 65537", "'invalid_strategy', 1", "'invalid_strategy'", "NULL", "NULL, 1", "'abc', 1", "1, 1", "'end_round ', 3")

OF_BUFFERS = tuple(f"HEX(ST_Buffer_Strategy({arguments}))" for arguments in STRATEGIES) + tuple(f"ST_AsText(ST_Buffer({arguments}))" for arguments in (
    "NULL, 1", "POINT(1, 1), NULL", "POINT(1, 1), 1, NULL", "'abc', 1", "'abc', NULL", "'', 1", "5, 1", "POINT(1, 1), 'a'", "POINT(1, 1), 1e309",
    "POINT(1, 1), 1e-12", "POINT(1, 1), 0",
    "POINT(1, 1), 1, 'abc'", "POINT(1, 1), 1, x'060000000000000000000000'", "POINT(1, 1), 1, x'070000000000000000000000'",
    "POINT(1, 1), 1, x'0600000000000000000000'",
    "POINT(1, 1), 1, ST_Buffer_Strategy('point_square'), ST_Buffer_Strategy('point_square')",
    "ST_GeomFromText('linestring(0 0,4 4)'), 1, ST_Buffer_Strategy('end_flat'), ST_Buffer_Strategy('end_round', 4)",
    "ST_GeomFromText('linestring(1 1,1 1)'), 1, ST_Buffer_Strategy('point_square')", "ST_GeomFromText('point(1 1)', 4326), 1000",
    "ST_GeomFromText('point(-90 180)', 4326), 1000", "ST_GeomFromText('point(89.999 -180)', 4326), 1000", "ST_GeomFromText('point(1 1)', 4326), -1",
    "ST_GeomFromText('point(1 1)', 4326), 1, ST_Buffer_Strategy('point_circle', 8)", "ST_GeomFromText('linestring(1 1,2 2)', 4326), 1",
))


def geometries():
    """`item_geofunc.cc`"""
    shapes = [f"ST_GeomFromText('{shape}')" for shape in SHAPES]
    out = each(("ST_AsText(ST_GeomFromText({0}))", "HEX(ST_AsBinary(ST_GeomFromText({0}, 4326)))"), [f"'{t}'" for t in GEOMETRY_TEXTS] + ["NULL", "1"])
    numbers = ("Dimension", "NumGeometries", "NumInteriorRings", "NumPoints", "IsEmpty", "IsClosed", "IsValid", "IsSimple", "Area", "Length", "GeometryType",
               "SRID", "X", "Latitude")
    made = ("StartPoint", "EndPoint", "ExteriorRing", "Envelope", "SwapXY", "Centroid", "ConvexHull", "Validate")
    out += [f"ST_{name}({shape})" for name in numbers for shape in shapes]
    out += [f"ST_AsText(ST_{name}({shape}))" for name in made for shape in shapes]
    out += [f"ST_AsText(ST_{name}({shape}, {n}))" for name in ("PointN", "GeometryN", "InteriorRingN") for shape in shapes for n in (1, 2)]
    out += each(("ST_AsGeoJSON({0})", "ST_AsText(ST_Simplify({0}, 1.5))", "ST_AsText(ST_LineInterpolatePoint({0}, 0.3))",
                 "ST_AsText(ST_LineInterpolatePoints({0}, 0.3))", "ST_AsText(ST_PointAtDistance({0}, 2.5))"), shapes)
    relations = ("Contains", "Within", "Equals", "Disjoint", "Intersects", "Touches", "Crosses", "Overlaps")
    pairs = [shapes[i] for i in (2, 3, 4, 7, 8, 9, 10, 12, 13)]
    for a in pairs:
        out += ["CONCAT_WS(',', " + ", ".join(f"ST_{r}({a}, {b})" for r in relations) + ")" for b in pairs]
        # MBRCrosses is none of MySQL's functions.
        of_rectangles = [f"MBR{r}" for r in (*relations, "Covers") if r != "Crosses"]
        out += ["CONCAT_WS(',', " + ", ".join(f"{r}({a}, {b})" for r in (*of_rectangles, "ST_Distance")) + ")" for b in pairs]
    pairs = [*shapes, "ST_GeomFromText('linestring(1 1,1 1)')"]
    for a in pairs:
        out += ["CONCAT_WS('; ', " + ", ".join(f"ST_AsText(ST_{o}({a}, {b}))" for o in SET_OPERATIONS) + ")" for b in pairs]
    types = ("POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "MULTILINESTRING", "MULTIPOLYGON", "GEOMETRYCOLLECTION")
    out += [f"ST_AsText(CAST({shape} AS {t}))" for shape in shapes for t in types]
    out += [f"ST_{name}Distance({a}, {b})" for name in ("Hausdorff", "Frechet") for a in shapes[3:7] for b in shapes[3:7]]
    few = ("ST_Buffer_Strategy('point_circle', 6)", "ST_Buffer_Strategy('join_round', 8)", "ST_Buffer_Strategy('end_round', 7)")
    chosen = ((), *((f,) for f in few), few[1:], few, ("ST_Buffer_Strategy('join_miter', 3)", "ST_Buffer_Strategy('end_flat')"),
              ("ST_Buffer_Strategy('point_square')",))
    out += [f"ST_AsText(ST_Buffer({', '.join((shape, distance, *c))}))" for shape in shapes for distance in ("0.75", "-0.25") for c in chosen]
    return out + list(GEOMETRY_OTHERS) + list(OF_SET_OPERATIONS) + list(OF_NUMBERS) + list(OF_BUFFERS)


GEOMETRY_OTHERS = (
    "HEX(POINT(1, 2))", "POINT(1)", "POINT(NULL, 1)", "POINT('a', 1)", "ST_AsText(LINESTRING(POINT(1, 1), POINT(2, 2)))", "LINESTRING(POINT(1, 1))",
    "ST_AsText(POLYGON(LINESTRING(POINT(0, 0), POINT(0, 1), POINT(1, 1), POINT(0, 0))))", "POLYGON(LINESTRING(POINT(0, 0), POINT(0, 1)))",
    "ST_AsText(MULTIPOINT(POINT(1, 1), POINT(2, 2)))", "MULTIPOINT(1)", "ST_AsText(GEOMETRYCOLLECTION(POINT(1, 1), GEOMETRYCOLLECTION()))",
    "GEOMETRYCOLLECTION(NULL)", "ST_AsText(ST_GeomFromText('point(10 20)', 4326, 'axis-order=long-lat'))", "ST_GeomFromText('point(1 1)', 99999)",
    "ST_AsText(ST_GeomFromText('point(10 20)', 4326), 'axis-order=long-lat')", "ST_GeomFromText('point(10 20)', 4326, 'axis-order=x')",
    "ST_GeomFromText('point(10 20)', 4326, 'axis=long-lat')", "ST_GeomFromText('point(10 20)', 4326, 'a=b,,c=d')", "ST_GeomFromText('point(1 1)', -1)",
    "ST_GeomFromText('point(100 200)', 4326)", "ST_GeomFromText('point(91 20)', 4326)", "ST_GeomFromText('point(-90 180)', 4326)",
    "ST_X(ST_GeomFromText('point(10 20)', 4326))", "ST_Latitude(ST_GeomFromText('point(10 20)', 4326))", "ST_Longitude(ST_GeomFromText('point(10 20)', 4326))",
    "ST_AsText(ST_X(POINT(1, 2), 5))", "ST_AsText(ST_Longitude(ST_GeomFromText('point(10 20)', 4326), 30))", "ST_X(ST_GeomFromText('point(10 20)', 4326), 300)",
    "ST_SRID(ST_SRID(POINT(1, 2), 4326))", "ST_SRID(POINT(1, 200), 4326)", "ST_SRID(POINT(1, 2), 5)",
    "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326))", "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326), 'foot')",
    "ST_Length(ST_GeomFromText('linestring(0 0,10 10)'), 'metre')", "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326), 'nosuch')",
    "ST_Distance(ST_GeomFromText('point(10 20)', 4326), ST_GeomFromText('point(11 21)', 4326))", "ST_Distance_Sphere(POINT(1, 2), POINT(3, 4))",
    "ST_Distance_Sphere(ST_GeomFromText('point(10 20)', 4326), ST_GeomFromText('point(11 21)', 4326), 1000)", "ST_Distance_Sphere(POINT(1, 200), POINT(3, 4))",
    "ST_Distance(POINT(1, 1), ST_SRID(POINT(1, 1), 4326))", "ST_AsText(ST_MakeEnvelope(POINT(0, 0), POINT(1, 2)))",
    "ST_MakeEnvelope(POINT(0, 0), ST_SRID(POINT(1, 2), 4326))",
    "ST_GeoHash(POINT(-5.6, 42.6), 5)", "ST_GeoHash(-5.6, 42.6, 25)", "ST_GeoHash(1, 91, 5)", "ST_GeoHash(1, 1, 0)", "ST_GeoHash(NULL, 1, 5)",
    "ST_LatFromGeoHash('ezs42')", "ST_LongFromGeoHash('EZS42')", "ST_LatFromGeoHash('a')", "ST_LatFromGeoHash(1)", "ST_AsText(ST_PointFromGeoHash('ezs42', 0))",
    "ST_PointFromGeoHash('ezs42', 'a')", "ST_PointFromGeoHash('', 0)", "ST_X(1)", "ST_X('abc')", "ST_AsText(NULL)", "ST_Area('')", "POINT(1, 2) = POINT(1, 2)",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2]}'))", "ST_GeomFromGeoJSON('{\"type\": \"Point\"}')",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2, 3]}', 2, 0))",
    "ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2, 3]}')",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Feature\", \"properties\": null, \"geometry\": {\"type\": \"LineString\", "
    "\"coordinates\": [[1, 2], [3, 4]]}}'))",
    "ST_GeomFromGeoJSON('[1]')", "ST_AsGeoJSON(ST_GeomFromText('point(1.23456 2.98765)'), 2)", "ST_AsGeoJSON(ST_GeomFromText('point(1 2)', 4326), 5, 7)",
    "ST_AsGeoJSON(POINT(1, 2), -1)", "ST_AsGeoJSON(POINT(1, 2), 1, 8)", "ST_AsText(ST_GeomFromWKB(ST_AsBinary(POINT(1, 2)), 4326))", "ST_GeomFromWKB('abc')",
    "ST_AsText(ST_GeomFromWKB(x'00000000013FF00000000000004000000000000000'))", "ST_LineFromText('point(1 1)')", "ST_GeomCollFromText('multipoint(1 1)')",
)


if __name__ == "__main__":
    print(*dict.fromkeys(geometries()), sep="\n")
