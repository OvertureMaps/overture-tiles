import java.io.*;
public class JavaMathSamples {
  public static void main(String[] a) throws Exception {
    double RAD = Math.PI / 180;
    java.util.Random r = new java.util.Random(42);
    try (var out = new DataOutputStream(new BufferedOutputStream(new FileOutputStream(a.length > 0 ? a[0] : "/tmp/jm/java.bin")))) {
      for (int i = 0; i < 2_000_000; i++) {
        double lat = i < 1_000_000 ? (r.nextDouble() * 170 - 85) : Math.round((r.nextDouble() * 170 - 85) * 1e7) / 1e7;
        double sin = Math.sin(lat * RAD);
        double y = 0.5 - 0.25 * Math.log((1 + sin) / (1 - sin)) / Math.PI;
        out.writeDouble(lat); out.writeDouble(sin); out.writeDouble(y);
      }
    }
  }
}
