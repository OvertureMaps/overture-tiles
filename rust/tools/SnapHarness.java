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
 * reports which repair path JTS took, plus intermediate results for comparison.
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
