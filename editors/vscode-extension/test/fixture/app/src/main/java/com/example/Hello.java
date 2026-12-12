package com.example;

public class Hello {
    public String welcome() {
        Greeting greeting = new Greeting("world");
        return greeting.greet();
    }
}
