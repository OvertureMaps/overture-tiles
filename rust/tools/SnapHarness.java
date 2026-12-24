import com.onthegomap.planetiler.geo.GeoUtils;
import com.onthegomap.planetiler.stats.Stats;
import java.nio.file.Files;
import java.nio.file.Path;
import org.locationtech.jts.geom.Geometry;
import org.locationtech.jts.io.WKBReader;
import org.locationtech.jts.io.WKBWriter;
import org.locationtech.jts.operation.overlayng.OverlayNG;
import org.locationtech.jts.precision.GeometryPrecisionReducer;

/**
 * Runs Planetiler's GeoUtils.snapAndFixPolygon on a tile piece written by `overture-tiles debug-piece` and
 * reports which repair path JTS took, plus intermediate results for comparison with GEOS.
 *
 * Usage: java -cp planetiler.jar SnapHarness.java <prefix>
 */
public class SnapHarness {
  public static void main(String[] args) throws Exception {
    String prefix = args[0];
    Geometry input = new WKBReader().read(Files.readAllBytes(Path.of(prefix + ".wkb")));
    Stats stats = Stats.inMemory();
    Geometry out = GeoUtils.snapAndFixPolygon(input, stats, "render");
    System.out.println("planetiler data errors: " + stats.dataErrors());
    Files.write(Path.of(prefix + ".planetiler.wkb"), new WKBWriter().write(out));
    Path ours = Path.of(prefix + ".ours.wkb");
    if (Files.exists(ours)) {
      Geometry g = new WKBReader().read(Files.readAllBytes(ours));
      System.out.println("planetiler vs overture-tiles: equalsExact=" + out.equalsExact(g) + " normalizedEqual="
        + out.norm().equalsExact(g.norm()) + " numPoints=" + out.getNumPoints() + "/" + g.getNumPoints());
    }

    // step by step: buffer(0) then reduce, to see where JTS throws
    Geometry fixed = input.isValid() ? input : input.buffer(0);
    Files.write(Path.of(prefix + ".jts-buffer0.wkb"), new WKBWriter().write(fixed));
    Path geosBuffer0 = Path.of(prefix + ".geos-buffer0.wkb");
    if (Files.exists(geosBuffer0)) {
      Geometry g = new WKBReader().read(Files.readAllBytes(geosBuffer0));
      System.out.println("buffer(0) JTS vs GEOS: equalsExact=" + fixed.equalsExact(g) + " normalizedEqual="
        + fixed.norm().equalsExact(g.norm()) + " numGeometries=" + fixed.getNumGeometries() + "/" + g.getNumGeometries()
        + " numPoints=" + fixed.getNumPoints() + "/" + g.getNumPoints());
      for (int i = 0; i < Math.min(fixed.getNumGeometries(), g.getNumGeometries()); i++) {
        if (!fixed.getGeometryN(i).equalsExact(g.getGeometryN(i))) {
          System.out.println("  first differing polygon " + i + ": JTS " + fixed.getGeometryN(i).getNumPoints()
            + " pts starting " + fixed.getGeometryN(i).getCoordinate() + ", GEOS " + g.getGeometryN(i).getNumPoints()
            + " pts starting " + g.getGeometryN(i).getCoordinate());
          break;
        }
      }
      try {
        GeometryPrecisionReducer.reduce(g, GeoUtils.TILE_PRECISION);
        System.out.println("JTS reduce(GEOS buffer0) ok");
      } catch (Exception e) {
        System.out.println("JTS reduce(GEOS buffer0) threw: " + e);
      }
      for (var entry : java.util.Map.of(
        "copy of JTS buffer0", fixed.copy(),
        "WKB round trip of JTS buffer0", new WKBReader().read(new WKBWriter().write(fixed)),
        "JTS buffer0 again", fixed).entrySet()) {
        try {
          GeometryPrecisionReducer.reduce(entry.getValue(), GeoUtils.TILE_PRECISION);
          System.out.println("JTS reduce(" + entry.getKey() + ") ok");
        } catch (Exception e) {
          System.out.println("JTS reduce(" + entry.getKey() + ") threw: " + e);
        }
      }
      System.out.println("coordinate classes: JTS buffer0 " + fixed.getCoordinate().getClass().getSimpleName()
        + ", GEOS " + g.getCoordinate().getClass().getSimpleName());
    }
    try {
      GeometryPrecisionReducer.reduce(fixed, GeoUtils.TILE_PRECISION);
      System.out.println("reduce(buffer0) ok");
    } catch (Exception e) {
      System.out.println("reduce(buffer0) threw: " + e);
      // PrecisionReducer drops the TopologyException, so rerun its overlay to see where it fails
      try {
        OverlayNG ov = new OverlayNG(fixed, null, GeoUtils.TILE_PRECISION, OverlayNG.UNION);
        var setAreaResultOnly = OverlayNG.class.getDeclaredMethod("setAreaResultOnly", boolean.class);
        setAreaResultOnly.setAccessible(true);
        setAreaResultOnly.invoke(ov, true);
        ov.getResult();
      } catch (Exception cause) {
        System.out.println("  overlay threw: " + cause);
        for (StackTraceElement el : cause.getStackTrace()) {
          System.out.println("    at " + el);
        }
      }
    }
  }
}
