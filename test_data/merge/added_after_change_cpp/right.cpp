void drawScene(Scene& scene, const Options& options)
{
    std::vector<Shape> shapes = collectShapes(scene);
    if(!shapes.empty())
    {
        drawShapes(scene, shapes, options, cache);

        scene.notifyDrawn(shapes.size());
    }
}
