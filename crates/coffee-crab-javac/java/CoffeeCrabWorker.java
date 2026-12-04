// coffee-crab-ls javac worker: a long-lived helper JVM that runs javac on request.
// Protocol: one JSON object per line on stdin, one JSON object per line on stdout.
// Requests: {"id":N,"method":"ping|generate|compile|diagnose|oracle|shutdown", ...}
import com.sun.source.tree.*;
import com.sun.source.util.*;
import com.sun.tools.javac.api.JavacTaskImpl;
import com.sun.tools.javac.tree.JCTree;
import java.io.*;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.nio.file.attribute.FileTime;
import java.util.*;
import javax.annotation.processing.Processor;
import javax.lang.model.element.*;
import javax.lang.model.type.*;
import javax.lang.model.util.Types;
import javax.tools.*;

public class CoffeeCrabWorker {
  static final JavaCompiler COMPILER = ToolProvider.getSystemJavaCompiler();
  static final Map<String, StandardJavaFileManager> FILE_MANAGERS = new HashMap<>();
  static PrintStream out;

  public static void main(String[] args) throws Exception {
    out = new PrintStream(new FileOutputStream(FileDescriptor.out), true, StandardCharsets.UTF_8);
    System.setOut(new PrintStream(OutputStream.nullOutputStream()));
    BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
    String line;
    while ((line = in.readLine()) != null) {
      if (line.isBlank()) continue;
      Map<String, Object> req;
      try {
        req = Json.obj(Json.parse(line));
      } catch (Exception e) {
        continue;
      }
      Object id = req.get("id");
      Map<String, Object> resp = new LinkedHashMap<>();
      resp.put("id", id);
      try {
        String method = (String) req.get("method");
        switch (method) {
          case "ping" -> resp.put("result", "pong");
          case "generate" -> resp.put("result", generate(req));
          case "compile" -> resp.put("result", compile(req));
          case "diagnose" -> resp.put("result", diagnose(req));
          case "oracle" -> resp.put("result", oracle(req));
          case "shutdown" -> {
            out.println(Json.write(resp));
            return;
          }
          default -> resp.put("error", "unknown method " + method);
        }
      } catch (Throwable t) {
        StringWriter sw = new StringWriter();
        t.printStackTrace(new PrintWriter(sw));
        resp.put("error", sw.toString());
      }
      out.println(Json.write(resp));
    }
  }

  // ------------------------------------------------------------------ helpers

  @SuppressWarnings("unchecked")
  static List<String> strings(Map<String, Object> req, String key) {
    Object v = req.get(key);
    if (v == null) return List.of();
    List<String> r = new ArrayList<>();
    for (Object o : (List<Object>) v) r.add((String) o);
    return r;
  }

  static List<File> files(List<String> paths) {
    List<File> r = new ArrayList<>();
    for (String p : paths) {
      File f = new File(p);
      if (f.exists()) r.add(f);
    }
    return r;
  }

  static StandardJavaFileManager fileManager(String key, List<String> classpath, List<String> sourcepath) throws IOException {
    StandardJavaFileManager fm = FILE_MANAGERS.get(key);
    if (fm == null) {
      fm = COMPILER.getStandardFileManager(null, Locale.ROOT, StandardCharsets.UTF_8);
      if (FILE_MANAGERS.size() > 16) {
        for (StandardJavaFileManager old : FILE_MANAGERS.values()) old.close();
        FILE_MANAGERS.clear();
      }
      FILE_MANAGERS.put(key, fm);
    }
    fm.setLocation(StandardLocation.CLASS_PATH, files(classpath));
    fm.setLocation(StandardLocation.SOURCE_PATH, files(sourcepath));
    return fm;
  }

  static List<Map<String, Object>> diagnostics(DiagnosticCollector<JavaFileObject> dc) {
    List<Map<String, Object>> r = new ArrayList<>();
    for (Diagnostic<? extends JavaFileObject> d : dc.getDiagnostics()) {
      Map<String, Object> m = new LinkedHashMap<>();
      JavaFileObject src = d.getSource();
      m.put("path", src == null ? null : Paths.get(src.toUri()).toString());
      m.put("start", d.getStartPosition());
      m.put("end", d.getEndPosition());
      m.put("pos", d.getPosition());
      m.put("line", d.getLineNumber());
      m.put("column", d.getColumnNumber());
      m.put("kind", d.getKind().name());
      m.put("code", d.getCode());
      m.put("message", d.getMessage(Locale.ROOT));
      r.add(m);
    }
    return r;
  }

  /** In-memory source for an open editor buffer. */
  static final class Buffer extends SimpleJavaFileObject {
    final String text;

    Buffer(String path, String text) {
      super(new File(path).toURI(), Kind.SOURCE);
      this.text = text;
    }

    @Override
    public CharSequence getCharContent(boolean ignore) {
      return text;
    }
  }

  // ------------------------------------------------------------------ generate

  static Object generate(Map<String, Object> req) throws Exception {
    List<String> classpath = strings(req, "classpath");
    List<String> sourcepath = strings(req, "sourcepath");
    List<String> processorpath = strings(req, "processorpath");
    List<String> sources = strings(req, "sources");
    String outSource = (String) req.get("outSource");
    String outClass = (String) req.get("outClass");
    Map<String, Object> result = new LinkedHashMap<>();
    // discover processors and the annotations they handle
    URL[] urls = new URL[processorpath.size()];
    for (int i = 0; i < urls.length; i++) urls[i] = new File(processorpath.get(i)).toURI().toURL();
    URLClassLoader loader = new URLClassLoader(urls, CoffeeCrabWorker.class.getClassLoader());
    List<Processor> processors = new ArrayList<>();
    Set<String> supported = new TreeSet<>();
    for (Processor p : ServiceLoader.load(Processor.class, loader)) {
      processors.add(p);
      try {
        supported.addAll(p.getSupportedAnnotationTypes());
      } catch (Throwable t) {
        supported.add("*");
      }
    }
    result.put("processors", processors.stream().map(p -> p.getClass().getName()).toList());
    result.put("supportedAnnotations", new ArrayList<>(supported));
    if (processors.isEmpty() || sources.isEmpty()) {
      result.put("skipped", true);
      return result;
    }
    // skip when no source mentions a supported annotation
    if (!supported.contains("*")) {
      Set<String> simple = new HashSet<>();
      for (String a : supported) {
        String s = a.contains("/") ? a.substring(a.indexOf('/') + 1) : a;
        simple.add("@" + s.substring(s.lastIndexOf('.') + 1));
        int dot = s.lastIndexOf('.');
        int dot2 = dot > 0 ? s.lastIndexOf('.', dot - 1) : -1;
        if (dot2 >= 0) simple.add("@" + s.substring(dot2 + 1));
      }
      boolean any = false;
      outer:
      for (String f : sources) {
        String text;
        try {
          text = Files.readString(Path.of(f));
        } catch (Exception e) {
          continue;
        }
        for (String s : simple) {
          if (text.contains(s)) {
            any = true;
            break outer;
          }
        }
      }
      if (!any) {
        result.put("skipped", true);
        return result;
      }
    }
    Files.createDirectories(Path.of(outSource));
    Files.createDirectories(Path.of(outClass));
    StandardJavaFileManager fm = COMPILER.getStandardFileManager(null, Locale.ROOT, StandardCharsets.UTF_8);
    fm.setLocation(StandardLocation.CLASS_PATH, files(classpath));
    fm.setLocation(StandardLocation.SOURCE_PATH, files(sourcepath));
    fm.setLocation(StandardLocation.SOURCE_OUTPUT, List.of(new File(outSource)));
    fm.setLocation(StandardLocation.CLASS_OUTPUT, List.of(new File(outClass)));
    List<String> options = new ArrayList<>(List.of("-proc:only", "-implicit:none", "-nowarn", "-Xlint:none", "-Xmaxerrs", "100000"));
    Object release = req.get("release");
    if (release != null) options.addAll(List.of("--release", release.toString()));
    options.addAll(strings(req, "options"));
    DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
    Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromFiles(files(sources));
    JavaCompiler.CompilationTask task = COMPILER.getTask(null, fm, dc, options, null, units);
    task.setProcessors(processors);
    long t0 = System.nanoTime();
    boolean ok = task.call();
    result.put("ok", ok);
    result.put("millis", (System.nanoTime() - t0) / 1_000_000);
    List<Map<String, Object>> errs = new ArrayList<>();
    for (Map<String, Object> d : diagnostics(dc)) if ("ERROR".equals(d.get("kind")) && errs.size() < 20) errs.add(d);
    result.put("errors", errs);
    fm.close();
    loader.close();
    return result;
  }

  // ------------------------------------------------------------------ compile

  /**
   * Compiles a source set into class files (signatures for diagnose; no debug info, no
   * annotation processing, nothing for the sourcepath classes it reads). Every class file
   * gets the start time as its modification time, so a source edited since then is newer
   * and javac prefers it over the class file.
   */
  static Object compile(Map<String, Object> req) throws Exception {
    List<String> sources = strings(req, "sources");
    Path outClass = Path.of((String) req.get("outClass"));
    Files.createDirectories(outClass);
    StandardJavaFileManager fm = COMPILER.getStandardFileManager(null, Locale.ROOT, StandardCharsets.UTF_8);
    fm.setLocation(StandardLocation.CLASS_PATH, files(strings(req, "classpath")));
    fm.setLocation(StandardLocation.SOURCE_PATH, files(strings(req, "sourcepath")));
    fm.setLocation(StandardLocation.CLASS_OUTPUT, List.of(outClass.toFile()));
    List<String> options = new ArrayList<>(List.of("-proc:none", "-implicit:none", "-nowarn", "-Xlint:none", "-g:none", "-Xmaxerrs", "100"));
    Object release = req.get("release");
    if (release != null) options.addAll(List.of("--release", release.toString()));
    options.addAll(strings(req, "options"));
    DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
    JavaCompiler.CompilationTask task = COMPILER.getTask(null, fm, dc, options, null, fm.getJavaFileObjectsFromFiles(files(sources)));
    long start = System.currentTimeMillis();
    boolean ok = task.call();
    fm.close();
    long millis = System.currentTimeMillis() - start;
    FileTime time = FileTime.fromMillis(start);
    int[] classes = {0};
    try (var walk = Files.walk(outClass)) {
      walk.filter(f -> f.toString().endsWith(".class")).forEach(f -> {
        try {
          Files.setLastModifiedTime(f, time);
          classes[0]++;
        } catch (IOException e) {
          // an unstamped class file only loses to its source more often
        }
      });
    }
    Map<String, Object> result = new LinkedHashMap<>();
    result.put("ok", ok);
    result.put("millis", millis);
    result.put("start", start);
    result.put("classes", classes[0]);
    List<Map<String, Object>> errs = new ArrayList<>();
    for (Map<String, Object> d : diagnostics(dc)) if ("ERROR".equals(d.get("kind")) && errs.size() < 20) errs.add(d);
    result.put("errors", errs);
    return result;
  }

  // ------------------------------------------------------------------ diagnose

  static Object diagnose(Map<String, Object> req) throws Exception {
    List<String> classpath = strings(req, "classpath");
    List<String> sourcepath = strings(req, "sourcepath");
    String key = (String) req.getOrDefault("key", "");
    StandardJavaFileManager fm = fileManager(key, classpath, sourcepath);
    @SuppressWarnings("unchecked")
    List<Object> buffers = (List<Object>) req.get("files");
    List<JavaFileObject> units = new ArrayList<>();
    // other open buffers are compiled from memory too, but only `analyze` files are checked
    Set<String> analyzePaths = new HashSet<>();
    for (Object o : buffers) {
      Map<String, Object> b = Json.obj(o);
      Buffer buf = new Buffer((String) b.get("path"), (String) b.get("text"));
      units.add(buf);
      if (!Boolean.FALSE.equals(b.get("analyze"))) analyzePaths.add(Paths.get(buf.toUri()).toString());
    }
    List<String> options = new ArrayList<>(List.of("-proc:none", "-XDshould-stop.ifError=FLOW", "-Xmaxerrs", "1000", "-Xmaxwarns", "1000"));
    Object release = req.get("release");
    if (release != null) options.addAll(List.of("--release", release.toString()));
    options.addAll(strings(req, "options"));
    DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
    JavacTaskImpl task = (JavacTaskImpl) COMPILER.getTask(null, fm, dc, options, null, units);
    long t0 = System.nanoTime();
    Iterable<? extends CompilationUnitTree> parsed = task.parse();
    Iterable<? extends Element> entered = task.enter(parsed);
    Trees trees = Trees.instance(task);
    List<Element> explicit = new ArrayList<>();
    for (Element e : entered) {
      TreePath tp = trees.getPath(e);
      if (tp == null || analyzePaths.contains(Paths.get(tp.getCompilationUnit().getSourceFile().toUri()).toString())) explicit.add(e);
    }
    if (!explicit.isEmpty()) task.analyze(explicit);
    Map<String, Object> result = new LinkedHashMap<>();
    result.put("millis", (System.nanoTime() - t0) / 1_000_000);
    List<Map<String, Object>> ds = new ArrayList<>();
    for (Map<String, Object> d : diagnostics(dc)) if (d.get("path") != null && analyzePaths.contains(d.get("path"))) ds.add(d);
    result.put("diagnostics", ds);
    return result;
  }

  // ------------------------------------------------------------------ oracle

  static Object oracle(Map<String, Object> req) throws Exception {
    List<String> classpath = strings(req, "classpath");
    List<String> sourcepath = strings(req, "sourcepath");
    StandardJavaFileManager fm = fileManager((String) req.getOrDefault("key", ""), classpath, sourcepath);
    List<String> sources = strings(req, "sources");
    List<String> options = new ArrayList<>(List.of("-proc:none", "-XDshould-stop.ifError=FLOW", "-Xmaxerrs", "100000", "-nowarn"));
    Object release = req.get("release");
    if (release != null) options.addAll(List.of("--release", release.toString()));
    DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
    JavacTaskImpl task = (JavacTaskImpl) COMPILER.getTask(null, fm, dc, options, null, fm.getJavaFileObjectsFromFiles(files(sources)));
    Iterable<? extends CompilationUnitTree> parsed = task.parse();
    List<Element> explicit = new ArrayList<>();
    for (Element e : task.enter(parsed)) explicit.add(e);
    task.analyze(explicit);
    Trees trees = Trees.instance(task);
    Types types = task.getTypes();
    ELEMS = task.getElements();
    Map<String, Object> result = new LinkedHashMap<>();
    List<Object> filesOut = new ArrayList<>();
    for (CompilationUnitTree cu : parsed) {
      Map<String, Object> f = new LinkedHashMap<>();
      f.put("path", Paths.get(cu.getSourceFile().toUri()).toString());
      List<Object> sites = new ArrayList<>();
      SourcePositions sp = trees.getSourcePositions();
      Map<Element, Long> declPos = new HashMap<>();
      new TreePathScanner<Void, Void>() {
        String localKey(Element e, String k) {
          if (k != null && k.startsWith("V:")) {
            Long p = declPos.get(e);
            if (p != null) return k + "@" + p;
          }
          return k;
        }

        void emit(Tree t, long start, long end, Element e) {
          if (e == null || start < 0) return;
          String k = localKey(e, key(e, types));
          if (k == null) return;
          sites.add(List.of(start, end, k));
        }

        @Override
        public Void visitIdentifier(IdentifierTree t, Void v) {
          long s = sp.getStartPosition(cu, t);
          emit(t, s, sp.getEndPosition(cu, t), trees.getElement(getCurrentPath()));
          return super.visitIdentifier(t, v);
        }

        @Override
        public Void visitMemberSelect(MemberSelectTree t, Void v) {
          long e = sp.getEndPosition(cu, t);
          String name = t.getIdentifier().toString();
          emit(t, e - name.length(), e, trees.getElement(getCurrentPath()));
          return super.visitMemberSelect(t, v);
        }

        @Override
        public Void visitNewClass(NewClassTree t, Void v) {
          Element ctor = trees.getElement(getCurrentPath());
          Tree id = t.getIdentifier();
          if (id instanceof ParameterizedTypeTree pt) id = pt.getType();
          if (id instanceof AnnotatedTypeTree at) id = at.getUnderlyingType();
          long e = sp.getEndPosition(cu, id);
          String n = id instanceof MemberSelectTree ms ? ms.getIdentifier().toString() : id.toString();
          if (t.getClassBody() == null) emit(t, e - n.length(), e, ctor);
          // the class name itself is visited as identifier/member select (key = class)
          scan(t.getEnclosingExpression(), v);
          scan(t.getTypeArguments(), v);
          scan(t.getArguments(), v);
          scan(t.getClassBody(), v);
          return null;
        }

        @Override
        public Void visitMemberReference(MemberReferenceTree t, Void v) {
          long e = sp.getEndPosition(cu, t);
          String name = t.getName().toString();
          if (!name.equals("<init>")) emit(t, e - name.length(), e, trees.getElement(getCurrentPath()));
          return super.visitMemberReference(t, v);
        }

        @Override
        public Void visitVariable(VariableTree t, Void v) {
          // declarations: record their name position so local references can be matched
          int pos = ((JCTree) t).pos;
          Element e = trees.getElement(getCurrentPath());
          if (e != null) {
            declPos.put(e, (long) pos);
            String k = localKey(e, key(e, types));
            if (k != null) sites.add(List.of((long) pos, (long) pos + t.getName().length(), "D" + k));
          }
          return super.visitVariable(t, v);
        }
      }.scan(cu, null);
      f.put("sites", sites);
      filesOut.add(f);
    }
    result.put("files", filesOut);
    int errors = 0;
    for (Diagnostic<?> d : dc.getDiagnostics()) if (d.getKind() == Diagnostic.Kind.ERROR) errors++;
    result.put("errors", errors);
    return result;
  }

  static javax.lang.model.util.Elements ELEMS;

  static String binary(Element e) {
    if (e instanceof TypeElement te) {
      return ELEMS.getBinaryName(te).toString().replace('.', '/');
    }
    return null;
  }

  static void erasedDescriptor(TypeMirror t, Types types, StringBuilder sb) {
    TypeMirror er = types.erasure(t);
    switch (er.getKind()) {
      case BOOLEAN -> sb.append('Z');
      case BYTE -> sb.append('B');
      case SHORT -> sb.append('S');
      case CHAR -> sb.append('C');
      case INT -> sb.append('I');
      case LONG -> sb.append('J');
      case FLOAT -> sb.append('F');
      case DOUBLE -> sb.append('D');
      case VOID -> sb.append('V');
      case ARRAY -> {
        sb.append('[');
        erasedDescriptor(((ArrayType) er).getComponentType(), types, sb);
      }
      case DECLARED -> sb.append('L').append(binary(((DeclaredType) er).asElement())).append(';');
      default -> sb.append("Ljava/lang/Object;");
    }
  }

  /** Stable symbol key shared with the Rust side. */
  static String key(Element e, Types types) {
    switch (e.getKind()) {
      case CLASS, INTERFACE, ENUM, RECORD, ANNOTATION_TYPE -> {
        return "C:" + binary(e);
      }
      case METHOD, CONSTRUCTOR -> {
        Element owner = e.getEnclosingElement();
        StringBuilder sb = new StringBuilder("M:").append(binary(owner)).append('#');
        sb.append(e.getKind() == ElementKind.CONSTRUCTOR ? "<init>" : e.getSimpleName().toString()).append('(');
        ExecutableElement ee = (ExecutableElement) e;
        // javac adds synthetic outer-instance parameters only in class files; source params are what we want
        for (VariableElement p : ee.getParameters()) erasedDescriptor(p.asType(), types, sb);
        return sb.append(')').toString();
      }
      case FIELD, ENUM_CONSTANT -> {
        return "F:" + binary(e.getEnclosingElement()) + "#" + e.getSimpleName();
      }
      case LOCAL_VARIABLE, PARAMETER, EXCEPTION_PARAMETER, RESOURCE_VARIABLE, BINDING_VARIABLE -> {
        return "V:" + e.getSimpleName();
      }
      case RECORD_COMPONENT -> {
        return "F:" + binary(e.getEnclosingElement()) + "#" + e.getSimpleName();
      }
      case TYPE_PARAMETER -> {
        return "T:" + e.getSimpleName();
      }
      case PACKAGE -> {
        return "P:" + ((PackageElement) e).getQualifiedName();
      }
      default -> {
        return null;
      }
    }
  }

  // ------------------------------------------------------------------ JSON

  static final class Json {
    final String s;
    int i;

    Json(String s) {
      this.s = s;
    }

    @SuppressWarnings("unchecked")
    static Map<String, Object> obj(Object o) {
      return (Map<String, Object>) o;
    }

    static Object parse(String s) {
      Json j = new Json(s);
      return j.value();
    }

    void ws() {
      while (i < s.length() && Character.isWhitespace(s.charAt(i))) i++;
    }

    Object value() {
      ws();
      char c = s.charAt(i);
      if (c == '{') {
        i++;
        Map<String, Object> m = new LinkedHashMap<>();
        ws();
        if (s.charAt(i) == '}') {
          i++;
          return m;
        }
        while (true) {
          ws();
          String k = str();
          ws();
          i++; // :
          m.put(k, value());
          ws();
          if (s.charAt(i++) == '}') return m;
        }
      }
      if (c == '[') {
        i++;
        List<Object> l = new ArrayList<>();
        ws();
        if (s.charAt(i) == ']') {
          i++;
          return l;
        }
        while (true) {
          l.add(value());
          ws();
          if (s.charAt(i++) == ']') return l;
        }
      }
      if (c == '"') return str();
      if (s.startsWith("true", i)) {
        i += 4;
        return true;
      }
      if (s.startsWith("false", i)) {
        i += 5;
        return false;
      }
      if (s.startsWith("null", i)) {
        i += 4;
        return null;
      }
      int st = i;
      while (i < s.length() && "+-0123456789.eE".indexOf(s.charAt(i)) >= 0) i++;
      String num = s.substring(st, i);
      if (num.contains(".") || num.contains("e") || num.contains("E")) return Double.parseDouble(num);
      return Long.parseLong(num);
    }

    String str() {
      StringBuilder sb = new StringBuilder();
      i++; // opening quote
      while (true) {
        char c = s.charAt(i++);
        if (c == '"') return sb.toString();
        if (c == '\\') {
          char e = s.charAt(i++);
          switch (e) {
            case 'n' -> sb.append('\n');
            case 't' -> sb.append('\t');
            case 'r' -> sb.append('\r');
            case 'b' -> sb.append('\b');
            case 'f' -> sb.append('\f');
            case 'u' -> {
              sb.append((char) Integer.parseInt(s.substring(i, i + 4), 16));
              i += 4;
            }
            default -> sb.append(e);
          }
        } else sb.append(c);
      }
    }

    static String write(Object o) {
      StringBuilder sb = new StringBuilder();
      write(o, sb);
      return sb.toString();
    }

    @SuppressWarnings("unchecked")
    static void write(Object o, StringBuilder sb) {
      if (o == null) sb.append("null");
      else if (o instanceof String str) {
        sb.append('"');
        for (int k = 0; k < str.length(); k++) {
          char c = str.charAt(k);
          switch (c) {
            case '"' -> sb.append("\\\"");
            case '\\' -> sb.append("\\\\");
            case '\n' -> sb.append("\\n");
            case '\r' -> sb.append("\\r");
            case '\t' -> sb.append("\\t");
            default -> {
              if (c < 0x20) sb.append(String.format("\\u%04x", (int) c));
              else sb.append(c);
            }
          }
        }
        sb.append('"');
      } else if (o instanceof Map<?, ?> m) {
        sb.append('{');
        boolean first = true;
        for (Map.Entry<?, ?> e : m.entrySet()) {
          if (!first) sb.append(',');
          first = false;
          write(e.getKey().toString(), sb);
          sb.append(':');
          write(e.getValue(), sb);
        }
        sb.append('}');
      } else if (o instanceof Collection<?> c) {
        sb.append('[');
        boolean first = true;
        for (Object x : c) {
          if (!first) sb.append(',');
          first = false;
          write(x, sb);
        }
        sb.append(']');
      } else sb.append(o.toString());
    }
  }
}
