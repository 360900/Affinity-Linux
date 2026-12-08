// Same shape as Serif.Affinity.dll's target: an early-return block, then the base call.
namespace Serif.Affinity
{
    public class Window
    {
        protected virtual void OnMainWindowLoaded(object e) => System.Console.WriteLine("base");
    }

    public class Application : Window
    {
        static bool Blocked() => true;

        protected override void OnMainWindowLoaded(object e)
        {
            if (Blocked())
            {
                System.Console.WriteLine("blocked");
                return;
            }
            base.OnMainWindowLoaded(e);
            System.Console.WriteLine("loaded");
        }

        public static void Run() => new Application().OnMainWindowLoaded(null);
    }
}
