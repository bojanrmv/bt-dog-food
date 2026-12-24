// dog-food's test worker. dgf starts one per test project, on the test
// project's own runtime and dependencies (its runtimeconfig and deps.json),
// and keeps it running: the test assembly loads, compiles and warms up once,
// and every later test run costs only its tests. It hosts the VSTest adapter
// found next to the tests (xUnit, NUnit and MSTest each ship one), so it needs
// nothing per framework.
//
// Requests, one per line on standard input:
//   plan<TAB>file[<TAB>nocheck]   file of "test<TAB>mutant id:limit" lines: run those tests, each with its mutant,
//                                 which is stopped once the test reached it more often than the limit;
//                                 then run the failed tests again with no mutant (the kill check), unless
//                                 "nocheck": a test that fails again was failed by state the process
//                                 carries, not by its mutant
//                                 A test may have several lines (xUnit v2): its mutants then take turns in one
//                                 run, with the same class and collection fixtures. Instead of results, dgf
//                                 hears "try", then "pass" or "fail" with the test and the mutant, or "leak"
//                                 with the test when it fails without the mutant too and stops taking turns;
//                                 "unsure" comes last, for one that only a new process can judge
//   tests<TAB>file[<TAB>folder]   file holding a VSTest test filter (empty: every test): run the matching
//                                 tests; with a folder, record which mutants each test reaches there
//   list<TAB>file                 the tests a filter keeps, as results; none when that is not sure
//   names<TAB>file[<TAB>folder]   run the tests named in the file, one per line; a folder records reach
//   kill<TAB>file                 run the tests named in the file in that order, a class at a time, and
//                                 stop at the first failure (a worker started with one mutant on)
//   quit
// Replies on standard output: "ready<TAB>tests" once started (or "error<TAB>why" and exit), then for
// every request "result<TAB>test<TAB>passed|failed<TAB>ms<TAB>source file" lines, after a plan
// "activated<TAB>test<TAB>mutant id" for each planned mutant that took effect in its test and
// "polluted<TAB>test" for each failed test when the kill check found one that fails without its
// mutant, a "stats" line (bytes allocated so far, gen 0/1/2 collections, heap, working set, peak
// working set) and "done". Anything the tests write to the console goes to standard error.
// While a plan runs, "running<TAB>test" says a test started, and a passed test's result (after its
// "activated" line, if its mutant took effect) comes as soon as the next test starts, so a run
// stopped at its time limit keeps what it reported; a failed test's result waits for the kill check,
// and "failed<TAB>test" says it is over. "activated<TAB>test<TAB>mutant id<TAB>endless" says at once
// that a mutant went over its limit.
// A request that takes a while also gets "alive<TAB>seconds<TAB>results so far<TAB>running test<TAB>threads
// <TAB>queued work items<TAB>working set<TAB>gen 2 collections" every 5 seconds, for the debug log.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Runtime.Loader;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.VisualStudio.TestPlatform.ObjectModel;
using Microsoft.VisualStudio.TestPlatform.ObjectModel.Adapter;
using Microsoft.VisualStudio.TestPlatform.ObjectModel.Logging;

namespace DogFood.Worker
{
    public static class Program
    {
        public static int Main(string[] args)
        {
            var protocol = new StreamWriter(Console.OpenStandardOutput()) { AutoFlush = false };
            Console.SetOut(Console.Error);
            Switches.Share();
            try
            {
                return Serve(Path.GetFullPath(args[0]), protocol);
            }
            catch (Exception error)
            {
                protocol.WriteLine("error\t" + error.ToString().Replace('\n', ' ').Replace('\r', ' '));
                protocol.Flush();
                return 1;
            }
        }

        private static int Serve(string tests, StreamWriter protocol)
        {
            var folder = Path.GetDirectoryName(tests);
            // Adapters are copied next to the tests but not listed in their
            // deps.json: the test host loads them by path, and so does the worker.
            AssemblyLoadContext.Default.Resolving += (context, name) =>
            {
                var path = Path.Combine(folder, name.Name + ".dll");
                return File.Exists(path) ? context.LoadFromAssemblyPath(path) : null;
            };
            var adapters = Adapters.Load(folder);
            if (adapters.Executors.Count == 0)
            {
                protocol.WriteLine("error\tno test adapter next to " + tests);
                protocol.Flush();
                return 1;
            }
            var server = new Server(tests, adapters, protocol);
            protocol.WriteLine("ready\t" + server.Suite.Names.Count());
            protocol.Flush();
            string line;
            while ((line = Console.In.ReadLine()) != null && server.Handle(line))
            {
            }
            return 0;
        }

        /// Runs `run`, whose tests note in `folder` which mutants they reach; without one, only runs it.
        internal static void Recording(string folder, Action run)
        {
            Switches.Record(folder);
            try
            {
                run();
            }
            finally
            {
                Switches.Record(null);
            }
        }

        /// Runs the planned tests; each one's start turns its mutant on, and
        /// the switches note the planned mutants that took effect. Then the kill check: each
        /// failed test runs again with no mutant. One that fails again was
        /// failed by state this process carries (a static built with an
        /// earlier mutant on, a cached value), so no kill of this request can
        /// be trusted: every failed test is reported polluted. A test that
        /// passed again right after it failed (see `Checked`) needs no more.
        internal static void RunPlan(string[] lines, bool check, Suite suite, Recorder recorder)
        {
            var attempts = lines.Select(Attempt.Read).Where(a => a != null).GroupBy(a => a.Test).ToDictionary(g => g.Key, g => g.ToList());
            var activated = new System.Collections.Concurrent.ConcurrentDictionary<string, bool>();
            var limits = new Dictionary<string, int>();
            recorder.Plan = new Dictionary<string, int>();
            recorder.Limits = limits;
            attempts.Values.Select(a => a[0]).ToList().ForEach(recorder.Turn);
            recorder.PlanActivated = activated;
            recorder.Repeats = attempts.Values.Any(a => a.Count > 1) ? attempts : null;
            recorder.Checks = check || recorder.Repeats != null;
            try
            {
                Switches.Plan(recorder.Plan, attempts.Values.SelectMany(a => a).Select(a => a.Mutant), activated);
                Switches.Limit(limits, recorder.Tell);
                suite.Run(attempts.Keys, recorder);
            }
            finally
            {
                recorder.End();
                Switches.Plan(null, null, null);
                Switches.Limit(null, null);
                recorder.Close();
                recorder.Tell = null;
            }
            recorder.Activated.AddRange(activated.Keys);
            Settle(check, suite, recorder);
        }

        /// The kill check with new fixtures, where one is needed.
        private static void Settle(bool check, Suite suite, Recorder recorder)
        {
            if (recorder.Repeats != null)
            {
                SettleLeaks(check, suite, recorder);
                return;
            }
            var failed = recorder.Results.Where(r => !r.Passed && !recorder.Confirmed.Contains(r.Name)).Select(r => r.Name).ToList();
            if (check && FailWithoutMutants(failed, suite))
            {
                recorder.Polluted.AddRange(failed);
            }
        }

        /// The kill check with new fixtures, for the tests that failed without a mutant in those they had.
        /// Only a test's first mutant can be judged by it: a later one had fixtures that others used.
        private static void SettleLeaks(bool check, Suite suite, Recorder recorder)
        {
            var leaks = recorder.Leaks;
            var polluted = check && FailWithoutMutants(leaks.Select(a => a.Test).ToList(), suite);
            foreach (var first in leaks.Where(a => a == recorder.Repeats[a.Test][0]))
            {
                recorder.Outcomes.Add((polluted ? "unsure\t" : "fail\t") + first);
            }
            if (polluted)
            {
                recorder.Polluted.AddRange(leaks.Select(a => a.Test));
            }
        }

        /// The kill check in one run: a test run of its own per failed test
        /// costs more than the tests do.
        private static bool FailWithoutMutants(List<string> names, Suite suite)
        {
            if (names.Count == 0)
            {
                return false;
            }
            var again = new Recorder();
            suite.Run(names, again);
            return again.Results.Any(r => !r.Passed);
        }

        /// Runs `names` in that order, a class at a time, and stops at the
        /// first failure: in a worker started with one mutant on, one failing
        /// test decides it.
        internal static void RunUntilKilled(string[] names, Suite suite, Recorder recorder)
        {
            foreach (var group in ByClass(names.Where(n => n.Length > 0)))
            {
                suite.Run(group, recorder);
                if (recorder.Results.Any(r => !r.Passed))
                {
                    return;
                }
            }
        }

        /// Consecutive names of one class, in order.
        internal static IEnumerable<List<string>> ByClass(IEnumerable<string> names)
        {
            var group = new List<string>();
            string current = null;
            foreach (var name in names)
            {
                var cls = ClassOf(name);
                if (group.Count > 0 && cls != current)
                {
                    yield return group;
                    group = new List<string>();
                }
                current = cls;
                group.Add(name);
            }
            if (group.Count > 0)
            {
                yield return group;
            }
        }

        private static string ClassOf(string name)
        {
            var paren = name.IndexOf('(');
            var method = paren > 0 ? name.Substring(0, paren) : name;
            var dot = method.LastIndexOf('.');
            return dot > 0 ? method.Substring(0, dot) : method;
        }

        /// The tests a filter keeps, with the test platform's own matching; none when that is not sure to be
        /// what the adapter would run: it keeps only some of the rows of a test or a test that runs only when
        /// asked for by name, or it names a property no test has.
        internal static IEnumerable<string> Matching(IEnumerable<string> names, string filter, Func<string, IEnumerable<TestCase>> cases)
        {
            if (filter.Length == 0)
            {
                return names;
            }
            var expression = new Context(RunSettings(), filter).GetTestCaseFilter(null, null);
            var asked = new Dictionary<string, bool>();
            var kept = names.Select(name => new { name, rows = cases(name).ToList() })
                .Select(test => new { test.name, test.rows, matching = test.rows.Count(row => expression.MatchTestCase(row, property => Ask(asked, row, property))) })
                .Where(test => test.matching > 0)
                .ToList();
            var sure = asked.Values.All(known => known) && kept.All(test => test.matching == test.rows.Count && !test.rows.Any(IsExplicit));
            return sure ? kept.Select(test => test.name) : new string[0];
        }

        /// Whether NUnit runs the test only when it is asked for.
        private static bool IsExplicit(TestCase test) => test.Properties.Any(p => p.Id == "NUnit.Explicit");

        /// The value of a test's property, and a note of whether any test has it.
        private static object Ask(Dictionary<string, bool> asked, TestCase test, string property)
        {
            var value = ValueOf(test, property);
            bool known;
            asked.TryGetValue(property, out known);
            asked[property] = known || value != null;
            return value;
        }

        /// What a filter compares with: a name, or the values of the test's traits and of the adapter's own
        /// properties (NUnit and MSTest keep categories in "TestCategory"). Only xUnit knows "DisplayName".
        private static object ValueOf(TestCase test, string property)
        {
            if (property == "FullyQualifiedName")
            {
                return test.FullyQualifiedName;
            }
            if (property == "DisplayName")
            {
                return IsOf(test, "xunit") ? test.DisplayName : null;
            }
            var values = Values(test, property);
            return values.Length == 0 ? null : values;
        }

        private static bool IsOf(TestCase test, string framework) => test.ExecutorUri.ToString().Contains(framework);

        private static string[] Values(TestCase test, string property)
        {
            var label = property == "Category" && IsOf(test, "nunit") ? "TestCategory" : property;
            var own = test.Properties.Where(p => p.Label == label).Select(p => test.GetPropertyValue(p));
            return test.Traits.Where(t => t.Name == property).Select(t => t.Value)
                .Concat(own.Where(v => v != null).SelectMany(v => v as string[] ?? new[] { v.ToString() }))
                .Distinct().ToArray();
        }

        /// Runs the tests that match the filter, the way the test host does:
        /// every adapter gets the assembly and applies the filter itself.
        internal static void RunFiltered(string tests, string filter, string reach, Adapters adapters, Recorder recorder)
        {
            var context = new Context(RunSettings(), filter.Length == 0 ? null : filter);
            Recording(reach, () =>
            {
                foreach (var executor in adapters.Executors.Values.Distinct())
                {
                    executor.RunTests(new[] { tests }, context, recorder);
                }
            });
        }

        /// What every test run is asked for: one test at a time,
        /// so the running test is always known.
        internal static string RunSettings()
        {
            return "<RunSettings>"
                + "<RunConfiguration><DisableParallelization>true</DisableParallelization><DisableAppDomain>true</DisableAppDomain></RunConfiguration>"
                + "<xUnit><ParallelizeTestCollections>false</ParallelizeTestCollections><MaxParallelThreads>1</MaxParallelThreads></xUnit>"
                + "<NUnit><NumberOfTestWorkers>0</NumberOfTestWorkers></NUnit>"
                + "<MSTest><Parallelize><Workers>1</Workers></Parallelize></MSTest>"
                + "</RunSettings>";
        }
    }

    /// Serves the requests of one dgf run.
    internal sealed class Server
    {
        private readonly string tests;
        private readonly Adapters adapters;
        private readonly StreamWriter protocol;
        public readonly Suite Suite;

        public Server(string tests, Adapters adapters, StreamWriter protocol)
        {
            this.tests = tests;
            this.adapters = adapters;
            this.protocol = protocol;
            var context = new Context(Program.RunSettings(), null);
            var found = new Found();
            foreach (var discoverer in adapters.Discoverers)
            {
                discoverer.DiscoverTests(new[] { tests }, context, new Recorder(), found);
            }
            var byName = found.Cases
                .GroupBy(c => c.Id).Select(g => g.First())
                .GroupBy(c => c.FullyQualifiedName)
                .ToDictionary(g => g.Key, g => g.ToList());
            Suite = XunitOrNull(tests) ?? new AdapterSuite(byName, adapters, context);
        }

        private static Suite XunitOrNull(string tests)
        {
            try
            {
                return XunitSuite.Load(tests);
            }
            catch (Exception error)
            {
                Console.Error.WriteLine("dgf worker: xUnit's engine did not load, the adapter runs the tests: " + error.Message);
                return null;
            }
        }

        /// Serves one request; false on "quit".
        public bool Handle(string line)
        {
            var parts = line.TrimEnd('\r', '\n').Split('\t');
            if (parts[0] == "quit")
            {
                return false;
            }
            var recorder = new Recorder();
            if (parts[0] == "plan")
            {
                recorder.Tell = Say;
            }
            try
            {
                using (parts[0] == "list" ? null : new Heartbeat(Say, () => recorder.Results.Count))
                {
                    Dispatch(parts, recorder);
                }
            }
            catch (Exception error)
            {
                Console.Error.WriteLine("dgf worker: " + error);
            }
            Reply(recorder);
            return true;
        }

        private void Dispatch(string[] parts, Recorder recorder)
        {
            var third = Part(parts, 2);
            var reach = third;
            switch (parts[0])
            {
                case "plan":
                    Program.RunPlan(File.ReadAllLines(parts[1]), third != "nocheck", Suite, recorder);
                    break;
                case "kill":
                    Program.RunUntilKilled(File.ReadAllLines(parts[1]), Suite, recorder);
                    break;
                case "tests":
                    RunMatching(File.ReadAllText(parts[1]).Trim(), reach, recorder);
                    break;
                case "list":
                    List(File.ReadAllText(parts[1]).Trim());
                    break;
                case "names":
                    Program.Recording(reach, () => Suite.Run(File.ReadAllLines(parts[1]), recorder));
                    break;
            }
        }

        /// xUnit's own engine tells what fixtures take, which its adapter does not; a filter is the adapter's to apply.
        private void RunMatching(string filter, string reach, Recorder recorder)
        {
            if (Suite is XunitSuite && filter.Length == 0)
            {
                Program.Recording(reach, () => Suite.Run(Suite.Names, recorder));
                return;
            }
            Program.RunFiltered(tests, filter, reach, adapters, recorder);
        }

        private static string Part(string[] parts, int i)
        {
            return parts.Length > i ? parts[i] : null;
        }

        private void List(string filter)
        {
            foreach (var name in Suite.Matching(filter))
            {
                protocol.WriteLine("result\t" + name + "\tpassed\t0\t");
            }
        }

        /// One line to dgf at once, from whichever thread.
        private void Say(string text)
        {
            lock (protocol)
            {
                protocol.WriteLine(text);
                protocol.Flush();
            }
        }

        private void Reply(Recorder recorder)
        {
            // dgf has the tests a plan told it about already.
            foreach (var result in recorder.Results.Where(r => recorder.Repeats == null && !recorder.Told.Contains(r.Name)))
            {
                protocol.WriteLine("result\t" + result.Name + "\t" + (result.Passed ? "passed" : "failed") + "\t" + result.Milliseconds + "\t" + result.File + "\t" + result.Setup + "\t" + (result.Setup.HasValue ? result.Own : (long?)null));
            }
            foreach (var pair in recorder.Activated.Concat(Switches.OnTogether.Select(id => "\t" + id)))
            {
                protocol.WriteLine("activated\t" + pair);
            }
            recorder.Outcomes.ForEach(protocol.WriteLine);
            foreach (var name in recorder.Polluted)
            {
                protocol.WriteLine("polluted\t" + name);
            }
            using (var self = Process.GetCurrentProcess())
            {
                protocol.WriteLine("stats\t" + GC.GetTotalAllocatedBytes() + "\t" + GC.CollectionCount(0) + "\t" + GC.CollectionCount(1) + "\t" + GC.CollectionCount(2) + "\t" + GC.GetTotalMemory(false) + "\t" + self.WorkingSet64 + "\t" + self.PeakWorkingSet64);
            }
            protocol.WriteLine("done");
            protocol.Flush();
        }
    }

    /// Says every few seconds what the worker is doing while a request runs,
    /// from a thread of its own so a stuck test or thread pool cannot stop it.
    internal sealed class Heartbeat : IDisposable
    {
        private readonly ManualResetEventSlim stop = new ManualResetEventSlim();
        private readonly Thread thread;

        public Heartbeat(Action<string> say, Func<int> results)
        {
            var clock = Stopwatch.StartNew();
            thread = new Thread(() =>
            {
                while (!stop.Wait(TimeSpan.FromSeconds(5)))
                {
                    try
                    {
                        using (var self = Process.GetCurrentProcess())
                        {
                            say("alive\t" + (long)clock.Elapsed.TotalSeconds + "\t" + results() + "\t" + Switches.Test + "\t" + ThreadPool.ThreadCount + "\t" + ThreadPool.PendingWorkItemCount + "\t" + self.WorkingSet64 + "\t" + GC.CollectionCount(2));
                        }
                    }
                    catch (Exception error) when (error is IOException || error is ObjectDisposedException)
                    {
                        return;
                    }
                }
            }) { IsBackground = true, Name = "dgf heartbeat", Priority = ThreadPriority.AboveNormal };
            thread.Start();
        }

        public void Dispose()
        {
            stop.Set();
            thread.Join();
        }
    }

    /// The tests by name, and a way to run some of them.
    internal abstract class Suite
    {
        public abstract IEnumerable<string> Names { get; }
        public abstract IEnumerable<string> Matching(string filter);
        public abstract void Run(IEnumerable<string> names, Recorder recorder);
    }

    /// Tests run through the VSTest adapter next to them.
    internal sealed class AdapterSuite : Suite
    {
        private readonly Dictionary<string, List<TestCase>> byName;
        private readonly Adapters adapters;
        private readonly Context context;

        public AdapterSuite(Dictionary<string, List<TestCase>> byName, Adapters adapters, Context context)
        {
            this.byName = byName;
            this.adapters = adapters;
            this.context = context;
        }

        public override IEnumerable<string> Names => byName.Keys;

        public override IEnumerable<string> Matching(string filter) => Program.Matching(byName.Keys, filter, n => byName[n]);

        public override void Run(IEnumerable<string> names, Recorder recorder)
        {
            var chosen = names.Where(byName.ContainsKey).SelectMany(n => byName[n]);
            foreach (var group in chosen.GroupBy(c => Adapters.Key(c.ExecutorUri)))
            {
                ITestExecutor executor;
                if (adapters.Executors.TryGetValue(group.Key, out executor))
                {
                    executor.RunTests(group.ToList(), context, recorder);
                }
            }
        }
    }

    /// xUnit v2 tests run by xUnit's own engine with synchronous messages: a
    /// test's start reaches the recorder on the test's thread before the test
    /// runs, so the switches always know it. The adapter reports it from
    /// another thread, sometimes after the test began.
    internal sealed class XunitSuite : Suite
    {
        private readonly Xunit.Abstractions.ITestFrameworkExecutor executor;
        private readonly Dictionary<string, List<Xunit.Abstractions.ITestCase>> byName;
        private readonly string source;

        private XunitSuite(Xunit.Abstractions.ITestFrameworkExecutor executor, Dictionary<string, List<Xunit.Abstractions.ITestCase>> byName, string source)
        {
            this.executor = executor;
            this.byName = byName;
            this.source = source;
        }

        public static XunitSuite Load(string tests)
        {
            if (!File.Exists(Path.Combine(Path.GetDirectoryName(tests), "xunit.execution.dotnet.dll")))
            {
                return null;
            }
            var assembly = Assembly.Load(AssemblyName.GetAssemblyName(tests));
            var framework = new Xunit.Sdk.XunitTestFramework(new XunitFound());
            var found = new XunitFound();
            using (var discoverer = framework.GetDiscoverer(Xunit.Sdk.Reflector.Wrap(assembly)))
            {
                var options = new XunitOptions();
                options.SetValue("xunit.discovery.PreEnumerateTheories", (bool?)true);
                discoverer.Find(false, found, options);
                found.Done.WaitOne();
            }
            var byName = found.Cases.GroupBy(Name).ToDictionary(g => g.Key, g => g.ToList());
            return byName.Count == 0 ? null : new XunitSuite(framework.GetExecutor(assembly.GetName()), byName, tests);
        }

        /// The name the adapter gives the test.
        public static string Name(Xunit.Abstractions.ITestCase test) => test.TestMethod.TestClass.Class.Name + "." + test.TestMethod.Method.Name;

        public override IEnumerable<string> Names => byName.Keys;

        public override IEnumerable<string> Matching(string filter) =>
            filter.IndexOf("DisplayName", StringComparison.OrdinalIgnoreCase) >= 0 && NamesDiffer()
                ? new string[0]
                : Program.Matching(byName.Keys, filter, n => byName[n].Select(AsTestCase));

        /// Whether the project's own xUnit settings give tests other display names than here.
        private bool NamesDiffer()
        {
            var folder = Path.GetDirectoryName(source);
            return new[] { "xunit.runner.json", Path.GetFileNameWithoutExtension(source) + ".xunit.runner.json" }
                .Select(name => Path.Combine(folder, name))
                .Any(file => File.Exists(file) && File.ReadAllText(file).IndexOf("methodDisplay", StringComparison.OrdinalIgnoreCase) >= 0);
        }

        private TestCase AsTestCase(Xunit.Abstractions.ITestCase test)
        {
            var found = new TestCase(Name(test), new Uri("executor://dgf/xunit"), source) { DisplayName = test.DisplayName };
            foreach (var trait in test.Traits)
            {
                found.Traits.AddRange(trait.Value.Select(value => new Trait(trait.Key, value)));
            }
            return found;
        }

        public override void Run(IEnumerable<string> names, Recorder recorder)
        {
            var chosen = names.Where(byName.ContainsKey).SelectMany(n => Checked.Of(n, byName[n], recorder)).ToList();
            if (chosen.Count == 0)
            {
                return;
            }
            var sink = new XunitRun(recorder);
            var options = new XunitOptions();
            options.SetValue("xunit.execution.SynchronousMessageReporting", (bool?)true);
            options.SetValue("xunit.execution.DisableParallelization", (bool?)true);
            options.SetValue("xunit.execution.MaxParallelThreads", (int?)1);
            executor.RunTests(chosen, sink, options);
            sink.Done.WaitOne();
        }
    }

    /// A test, all its rows, that runs again with no mutant on as soon as it failed with one: in the same
    /// class and collection fixtures, which can take far longer to build than the test. When it fails
    /// again, the fixtures may carry what the mutant did to them, and the kill check with new ones decides.
    /// Where a plan has several mutants for the test, they take turns in those fixtures too.
    internal sealed class Checked : Xunit.Sdk.IXunitTestCase
    {
        private readonly string name;
        private readonly Xunit.Sdk.IXunitTestCase test;
        private readonly List<Xunit.Sdk.IXunitTestCase> rows;
        private readonly Recorder recorder;

        private Checked(string name, List<Xunit.Sdk.IXunitTestCase> rows, Recorder recorder)
        {
            this.name = name;
            this.rows = rows;
            this.recorder = recorder;
            test = rows[0];
        }

        public static IEnumerable<Xunit.Abstractions.ITestCase> Of(string name, List<Xunit.Abstractions.ITestCase> rows, Recorder recorder)
        {
            var known = rows.OfType<Xunit.Sdk.IXunitTestCase>().ToList();
            return recorder.Checks && known.Count == rows.Count ? new[] { new Checked(name, known, recorder) } : rows;
        }

        public async Task<Xunit.Sdk.RunSummary> RunAsync(Xunit.Abstractions.IMessageSink diagnostics, Xunit.Sdk.IMessageBus bus, object[] arguments, Xunit.Sdk.ExceptionAggregator errors, CancellationTokenSource stop)
        {
            var total = new Xunit.Sdk.RunSummary();
            Func<Xunit.Sdk.IXunitTestCase, Xunit.Sdk.IMessageBus, Task<Xunit.Sdk.RunSummary>> run =
                (row, heard) => row.RunAsync(diagnostics, heard, arguments, new Xunit.Sdk.ExceptionAggregator(errors), stop);
            if (recorder.Repeats == null)
            {
                if (await Try(run, bus, total) == true)
                {
                    recorder.Confirm(name);
                }
                return total;
            }
            foreach (var attempt in recorder.Repeats[name])
            {
                recorder.Begin(attempt);
                var killed = await Try(run, bus, total);
                recorder.Ended(attempt, killed);
                if (killed == null)
                {
                    break;
                }
            }
            return total;
        }

        /// Runs the rows with the mutant that is on: whether they kill it, or null when a row fails without it too.
        private async Task<bool?> Try(Func<Xunit.Sdk.IXunitTestCase, Xunit.Sdk.IMessageBus, Task<Xunit.Sdk.RunSummary>> run, Xunit.Sdk.IMessageBus bus, Xunit.Sdk.RunSummary total)
        {
            foreach (var row in rows)
            {
                var ran = await run(row, bus);
                total.Aggregate(ran);
                if (ran.Failed > 0)
                {
                    return (await run(row, new Unheard())).Failed == 0 ? true : (bool?)null;
                }
            }
            return false;
        }

        public Exception InitializationException => test.InitializationException;
        public Xunit.Abstractions.IMethodInfo Method => test.Method;
        public int Timeout => test.Timeout;
        public string DisplayName => test.DisplayName;
        public string SkipReason => test.SkipReason;
        public Xunit.Abstractions.ISourceInformation SourceInformation
        {
            get => test.SourceInformation;
            set => test.SourceInformation = value;
        }
        public Xunit.Abstractions.ITestMethod TestMethod => test.TestMethod;
        public object[] TestMethodArguments => test.TestMethodArguments;
        public Dictionary<string, List<string>> Traits => test.Traits;
        public string UniqueID => test.UniqueID;

        public void Deserialize(Xunit.Abstractions.IXunitSerializationInfo info) => test.Deserialize(info);

        public void Serialize(Xunit.Abstractions.IXunitSerializationInfo info) => test.Serialize(info);

        private sealed class Unheard : Xunit.Sdk.IMessageBus
        {
            public bool QueueMessage(Xunit.Abstractions.IMessageSinkMessage message) => true;

            public void Dispose()
            {
            }
        }
    }

    /// A line of a plan, "test<TAB>mutant id:limit": a test with one mutant on.
    internal sealed class Attempt
    {
        public string Test;
        public int Mutant;
        public int? Limit;

        public static Attempt Read(string row)
        {
            var tab = row.LastIndexOf('\t');
            var numbers = row.Substring(tab + 1).Split(':');
            int id;
            int limit;
            if (tab <= 0 || !int.TryParse(numbers[0], out id))
            {
                return null;
            }
            return new Attempt
            {
                Test = row.Substring(0, tab),
                Mutant = id,
                Limit = numbers.Length > 1 && int.TryParse(numbers[1], out limit) ? limit : (int?)null,
            };
        }

        public override string ToString() => Test + "\t" + Mutant;
    }

    internal sealed class XunitOptions : Xunit.Abstractions.ITestFrameworkDiscoveryOptions, Xunit.Abstractions.ITestFrameworkExecutionOptions
    {
        private readonly Dictionary<string, object> values = new Dictionary<string, object>();

        public TValue GetValue<TValue>(string name)
        {
            object value;
            return values.TryGetValue(name, out value) && value is TValue typed ? typed : default(TValue);
        }

        public void SetValue<TValue>(string name, TValue value) => values[name] = value;
    }

    /// xUnit's discovered tests.
    internal sealed class XunitFound : Xunit.Abstractions.IMessageSink
    {
        public readonly List<Xunit.Abstractions.ITestCase> Cases = new List<Xunit.Abstractions.ITestCase>();
        public readonly ManualResetEvent Done = new ManualResetEvent(false);

        public bool OnMessage(Xunit.Abstractions.IMessageSinkMessage message)
        {
            if (message is Xunit.Abstractions.ITestCaseDiscoveryMessage found)
            {
                Cases.Add(found.TestCase);
            }
            else if (message is Xunit.Abstractions.IDiscoveryCompleteMessage)
            {
                Done.Set();
            }
            return true;
        }
    }

    /// Each test's start, result and end, as xUnit reports them.
    internal sealed class XunitRun : Xunit.Abstractions.IMessageSink
    {
        public readonly ManualResetEvent Done = new ManualResetEvent(false);
        private readonly Recorder recorder;
        private readonly Stopwatch between = new Stopwatch();
        private readonly HashSet<string> collection = new HashSet<string>();
        private bool failed;

        public XunitRun(Recorder recorder)
        {
            this.recorder = recorder;
        }

        public bool OnMessage(Xunit.Abstractions.IMessageSinkMessage message)
        {
            TimeSetup(message);
            switch (message)
            {
                case Xunit.Abstractions.ITestStarting starting:
                    failed = false;
                    recorder.Start(XunitSuite.Name(starting.TestCase));
                    break;
                case Xunit.Abstractions.ITestFailed _:
                    failed = true;
                    break;
                case Xunit.Abstractions.ITestFinished finished:
                    recorder.Finish(XunitSuite.Name(finished.TestCase), !failed, (long)(finished.ExecutionTime * 1000), "");
                    recorder.End();
                    break;
                case Xunit.Abstractions.ITestAssemblyFinished _:
                    Done.Set();
                    break;
            }
            return true;
        }

        /// The clock runs while a collection does and no test of it.
        private void TimeSetup(Xunit.Abstractions.IMessageSinkMessage message)
        {
            switch (message)
            {
                case Xunit.Abstractions.ITestCollectionStarting _:
                    recorder.Begin();
                    collection.Clear();
                    between.Restart();
                    break;
                case Xunit.Abstractions.ITestStarting starting:
                    between.Stop();
                    collection.Add(XunitSuite.Name(starting.TestCase));
                    break;
                case Xunit.Abstractions.ITestFinished _:
                    between.Start();
                    break;
                case Xunit.Abstractions.ITestCollectionFinished _:
                    recorder.SetUp(collection, between.ElapsedMilliseconds);
                    break;
            }
        }
    }

    /// What the mutant switches read (see DgfMutants.cs): each mutated assembly
    /// has its own copy of them, so the arrays are shared through AppDomain data.
    internal static class Switches
    {
        private static readonly int[] Signal = new int[64];
        private static readonly object[] State = new object[9];
        /// What a switch reads first: 0, or 2 where several mutants are on together and it has to look further.
        private static readonly int Usual = (Environment.GetEnvironmentVariable("DGF_MUTANT") ?? "").Contains(',') ? 2 : 0;

        /// Before the tests load. A worker started with mutants on keeps them on.
        public static void Share()
        {
            int id;
            Signal[1] = int.TryParse(Environment.GetEnvironmentVariable("DGF_MUTANT"), out id) ? id : -1;
            Signal[0] = Usual;
            Signal[2] = -1;
            Signal[33] = int.MaxValue;
            State[8] = new System.Collections.Concurrent.ConcurrentDictionary<int, bool>();
            State[4] = new System.Collections.Concurrent.ConcurrentDictionary<int, bool>();
            AppDomain.CurrentDomain.SetData("DgfSignal", Signal);
            AppDomain.CurrentDomain.SetData("DgfState", State);
        }

        public static void Record(string folder)
        {
            State[2] = folder;
            Volatile.Write(ref Signal[0], folder == null ? Usual : 1);
        }

        /// `mutants` are all the plan has; `plan` changes when a test's next one takes its turn.
        public static void Plan(Dictionary<string, int> plan, IEnumerable<int> mutants, System.Collections.Concurrent.ConcurrentDictionary<string, bool> activated)
        {
            State[5] = activated;
            State[1] = plan == null ? null : new HashSet<int>(mutants);
            State[0] = plan;
        }

        /// How often each test may reach its mutant, and who hears of one that was stopped (once each).
        public static void Limit(Dictionary<string, int> limits, Action<string> tell)
        {
            var told = new System.Collections.Concurrent.ConcurrentDictionary<string, bool>();
            State[6] = limits;
            State[7] = tell == null ? null : new Action<string>(line =>
            {
                if (told.TryAdd(line, true))
                {
                    tell("activated\t" + line);
                }
            });
        }

        private static int LimitOf(string test)
        {
            var limits = State[6] as Dictionary<string, int>;
            int limit;
            return limits != null && test != null && limits.TryGetValue(test, out limit) ? limit : int.MaxValue;
        }

        public static string Test
        {
            get => State[3] as string;
            set => State[3] = value;
        }

        /// The mutant on for the running test.
        public static int On
        {
            get => Signal[1];
            set
            {
                Signal[2] = -1;
                Signal[32] = 0;
                Signal[33] = LimitOf(Test);
                Volatile.Write(ref Signal[1], value);
            }
        }

        public static bool TookEffect(int id) => id >= 0 && Volatile.Read(ref Signal[2]) == id;

        public static System.Collections.Concurrent.ConcurrentDictionary<int, bool> Pending =>
            (System.Collections.Concurrent.ConcurrentDictionary<int, bool>)State[4];

        /// Those of several mutants on together that took effect, in whatever test.
        public static IEnumerable<int> OnTogether =>
            ((System.Collections.Concurrent.ConcurrentDictionary<int, bool>)State[8]).Keys;

        public static string Reach => State[2] as string;
    }

    /// Mutants the switches reached while no test was known: the adapter may
    /// report a test's start after the test began, and class fixtures run
    /// before it. They belong to the test that starts next (and its class).
    internal static class Pending
    {
        public static void Give(string test, string folder)
        {
            var text = Take(test);
            if (folder != null && text.Length > 0)
            {
                File.AppendAllText(Path.Combine(folder, "pending-" + Process.GetCurrentProcess().Id + ".txt"), text);
            }
        }

        /// "test<TAB>mutant" lines for the pending mutants, which are no longer pending.
        private static string Take(string test)
        {
            var pending = Switches.Pending;
            var text = new System.Text.StringBuilder();
            foreach (var id in pending.Keys)
            {
                bool ignored;
                if (pending.TryRemove(id, out ignored))
                {
                    text.Append(test).Append('\t').Append(id).Append('\n');
                }
            }
            return text.ToString();
        }
    }

    /// The discoverers and executors of every test adapter in a folder.
    internal sealed class Adapters
    {
        public readonly List<ITestDiscoverer> Discoverers = new List<ITestDiscoverer>();
        public readonly Dictionary<string, ITestExecutor> Executors = new Dictionary<string, ITestExecutor>();

        /// Test cases carry their executor's address as a Uri, which lowercases
        /// it and ends it with a slash.
        public static string Key(Uri uri)
        {
            return uri.ToString().TrimEnd('/').ToLowerInvariant();
        }

        public static Adapters Load(string folder)
        {
            var found = new Adapters();
            var types = Directory.GetFiles(folder, "*.dll")
                .Where(f => Path.GetFileName(f).IndexOf("testadapter", StringComparison.OrdinalIgnoreCase) >= 0)
                .SelectMany(TypesIn)
                .Where(t => !t.IsAbstract && t.IsClass && t.GetConstructor(Type.EmptyTypes) != null);
            foreach (var type in types)
            {
                found.Add(type);
            }
            return found;
        }

        private static IEnumerable<Type> TypesIn(string file)
        {
            try
            {
                return Assembly.LoadFrom(file).GetTypes();
            }
            catch (ReflectionTypeLoadException partial)
            {
                return partial.Types.Where(t => t != null);
            }
            catch (Exception)
            {
                return Enumerable.Empty<Type>();
            }
        }

        private void Add(Type type)
        {
            if (typeof(ITestDiscoverer).IsAssignableFrom(type) && Create(type) is ITestDiscoverer discoverer)
            {
                Discoverers.Add(discoverer);
            }
            var uri = type.GetCustomAttributesData()
                .FirstOrDefault(a => a.AttributeType.Name == "ExtensionUriAttribute")?
                .ConstructorArguments[0].Value as string;
            if (uri != null && typeof(ITestExecutor).IsAssignableFrom(type) && Create(type) is ITestExecutor executor)
            {
                Executors[Key(new Uri(uri))] = executor;
            }
        }

        private static object Create(Type type)
        {
            try
            {
                return Activator.CreateInstance(type);
            }
            catch (Exception)
            {
                return null;
            }
        }
    }

    internal sealed class Settings : IRunSettings
    {
        private readonly string xml;

        public Settings(string xml)
        {
            this.xml = xml;
        }

        public string SettingsXml => xml;

        public ISettingsProvider GetSettings(string settingsName) => null;
    }

    /// A test run's context; with a filter, the VSTest filter expression the
    /// adapters match their tests against.
    internal sealed class Context : IRunContext
    {
        private readonly string filter;

        public Context(string settings, string filter)
        {
            RunSettings = new Settings(settings);
            this.filter = filter;
        }

        public IRunSettings RunSettings { get; }
        public bool KeepAlive => false;
        public bool InIsolation => false;
        public bool IsDataCollectionEnabled => false;
        public bool IsBeingDebugged => false;
        public string TestRunDirectory { get; } = Path.Combine(Path.GetTempPath(), "dgf-worker-" + Process.GetCurrentProcess().Id);
        public string SolutionDirectory => null;

        public ITestCaseFilterExpression GetTestCaseFilter(IEnumerable<string> supportedProperties, Func<string, TestProperty> propertyProvider)
        {
            if (filter == null)
            {
                return null;
            }
            // The test platform's own filter types, from the test project's
            // copy of it: the same parsing and matching as dotnet test.
            var common = Assembly.Load(new AssemblyName("Microsoft.VisualStudio.TestPlatform.Common"));
            var wrapper = Activator.CreateInstance(
                common.GetType("Microsoft.VisualStudio.TestPlatform.Common.Filtering.FilterExpressionWrapper", true),
                new object[] { filter });
            return (ITestCaseFilterExpression)Activator.CreateInstance(
                common.GetType("Microsoft.VisualStudio.TestPlatform.Common.Filtering.TestCaseFilterExpression", true),
                new[] { wrapper });
        }
    }

    internal sealed class Found : ITestCaseDiscoverySink
    {
        public readonly List<TestCase> Cases = new List<TestCase>();

        public void SendTestCase(TestCase discoveredTest) => Cases.Add(discoveredTest);
    }

    internal sealed class Result
    {
        public string Name;
        public bool Passed;
        public long Milliseconds;
        public string File;
        /// What its test collection takes besides its tests: its fixtures and those of its classes,
        /// which every run with one of its tests builds. Null when the framework does not tell.
        public long? Setup;
        /// The test alone, without the fixtures built for the first one of its class.
        public long Own;
    }

    /// Tells the mutant switches which test runs and which mutant is on in it,
    /// and keeps each test's result: all rows of a
    /// theory or test case source together, failed when any row failed.
    internal sealed class Recorder : IFrameworkHandle
    {
        public readonly List<Result> Results = new List<Result>();
        /// "test<TAB>mutant id" for each planned mutant that took effect in its test.
        public readonly List<string> Activated = new List<string>();
        /// Failed tests whose failure the kill check could not pin on their mutant.
        public readonly List<string> Polluted = new List<string>();
        private readonly Dictionary<string, Result> byName = new Dictionary<string, Result>();
        // A test's time is the wall time since the one before it ended: with the class fixtures it set up.
        private readonly Stopwatch since = Stopwatch.StartNew();

        public bool EnableShutdownAfterTestRun { get; set; }

        public void RecordStart(TestCase testCase) => Start(testCase.FullyQualifiedName);

        public void RecordEnd(TestCase testCase, TestOutcome outcome) => End();

        public void RecordResult(TestResult testResult) =>
            Finish(testResult.TestCase.FullyQualifiedName, testResult.Outcome != TestOutcome.Failed, (long)testResult.Duration.TotalMilliseconds, testResult.TestCase.CodeFilePath);

        /// While a plan runs: says a line to dgf at once.
        public Action<string> Tell;
        /// The plan's mutant for each test, and the "test<TAB>mutant id" pairs that took effect so far.
        public Dictionary<string, int> Plan;
        public System.Collections.Concurrent.ConcurrentDictionary<string, bool> PlanActivated;
        /// How often each test may reach its mutant.
        public Dictionary<string, int> Limits;
        /// Each test's mutants, in turn, when the plan has several for one; null when it has not.
        public Dictionary<string, List<Attempt>> Repeats;
        /// The attempts that failed with no mutant on too, in the fixtures they had.
        public readonly List<Attempt> Leaks = new List<Attempt>();
        /// What came of attempts, to say at the end.
        public readonly List<string> Outcomes = new List<string>();
        /// Whether a failed test runs again at once.
        public bool Checks;
        /// Failed tests that passed again at once with no mutant on: their mutants are killed.
        public readonly HashSet<string> Confirmed = new HashSet<string>();
        /// The tests dgf already has the result of.
        public readonly HashSet<string> Told = new HashSet<string>();
        /// The test whose results are coming in.
        private string open;

        public void Start(string name)
        {
            End();
            Switches.Test = name;
            int id;
            if (Plan != null)
            {
                Switches.On = Plan.TryGetValue(name, out id) ? id : -1;
            }
            Pending.Give(name, Switches.Reach);
            if (Tell != null && name != open)
            {
                Close();
                open = name;
                Tell("running\t" + name);
            }
        }

        /// The test before is over (all rows of a theory, which share its
        /// name): when it passed, dgf gets its result at once, and whether
        /// its mutant took effect. A failed one waits for the kill check:
        /// dgf only hears that it is over, so a run stopped at its limit
        /// knows the test was not the one that hung.
        public void Close()
        {
            var result = Finished();
            if (result == null || Repeats != null)
            {
                return;
            }
            if (!result.Passed)
            {
                Tell("failed\t" + result.Name);
                return;
            }
            if (Told.Add(result.Name))
            {
                TellResult(result);
            }
        }

        /// The attempt's mutant is its test's from now on.
        public void Turn(Attempt attempt)
        {
            Plan[attempt.Test] = attempt.Mutant;
            if (attempt.Limit.HasValue)
            {
                Limits[attempt.Test] = attempt.Limit.Value;
            }
            else
            {
                Limits.Remove(attempt.Test);
            }
        }

        public void Begin(Attempt attempt)
        {
            Turn(attempt);
            Tell("try\t" + attempt);
        }

        /// dgf hears at once what came of an attempt; `killed` is null when it is not the mutant's doing.
        public void Ended(Attempt attempt, bool? killed)
        {
            if (PlanActivated.ContainsKey(attempt.ToString()))
            {
                Tell("activated\t" + attempt);
            }
            if (killed == null)
            {
                Leaks.Add(attempt);
                Tell("leak\t" + attempt.Test);
                return;
            }
            Tell((killed.Value ? "fail\t" : "pass\t") + attempt);
        }

        /// The failure of `test` is its mutant's: dgf gets the result at once.
        public void Confirm(string test)
        {
            Confirmed.Add(test);
            Result result;
            if (Tell != null && byName.TryGetValue(test, out result) && Told.Add(test))
            {
                open = null;
                TellResult(result);
            }
        }

        private void TellResult(Result result)
        {
            if (TookEffect(result.Name))
            {
                Tell("activated\t" + result.Name + "\t" + Plan[result.Name]);
            }
            Tell("result\t" + result.Name + "\t" + (result.Passed ? "passed" : "failed") + "\t" + result.Milliseconds + "\t" + result.File);
        }

        /// The result of the test whose results were coming in, while dgf is told.
        private Result Finished()
        {
            var name = open;
            open = null;
            Result result;
            return Tell != null && name != null && byName.TryGetValue(name, out result) ? result : null;
        }

        /// Whether the plan's mutant for `test` took effect in it.
        private bool TookEffect(string test)
        {
            int id;
            return Plan != null && PlanActivated != null && Plan.TryGetValue(test, out id) && PlanActivated.ContainsKey(test + "\t" + id);
        }

        /// The running test is over: its mutant goes off, and if it took effect that is noted.
        public void End()
        {
            var test = Switches.Test;
            if (Plan != null && test != null)
            {
                if (Switches.TookEffect(Switches.On))
                {
                    PlanActivated.TryAdd(test + "\t" + Switches.On, true);
                }
                Switches.On = -1;
            }
            Switches.Test = null;
        }

        public void Finish(string name, bool passed, long milliseconds, string file)
        {
            Result result;
            if (!byName.TryGetValue(name, out result))
            {
                result = new Result { Name = name, Passed = true, File = file ?? "" };
                byName[name] = result;
                Results.Add(result);
            }
            result.Passed &= passed;
            result.Own += milliseconds;
            result.Milliseconds += Math.Max(milliseconds, since.ElapsedMilliseconds);
            since.Restart();
        }

        /// The first tests are about to run: what came before is the worker's start, not a test's time.
        public void Begin()
        {
            if (Results.Count == 0)
            {
                since.Restart();
            }
        }

        public void SetUp(IEnumerable<string> tests, long milliseconds)
        {
            Result result;
            foreach (var test in tests)
            {
                if (byName.TryGetValue(test, out result))
                {
                    result.Setup = milliseconds;
                }
            }
        }

        public void RecordAttachments(IList<AttachmentSet> attachmentSets)
        {
        }

        public void SendMessage(TestMessageLevel testMessageLevel, string message)
        {
            if (testMessageLevel == TestMessageLevel.Error)
            {
                Console.Error.WriteLine(message);
            }
        }

        public int LaunchProcessWithDebuggerAttached(string filePath, string workingDirectory, string arguments, IDictionary<string, string> environmentVariables) => -1;
    }
}
